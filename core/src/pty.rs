use crate::devcontainer::{self, Dev};
use crate::error::AppError;
use crate::sandbox::{self, Sandbox};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const FLUSH_INTERVAL: Duration = Duration::from_millis(8);
const FLUSH_BYTES: usize = 64 * 1024;

struct Session {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    /// Docker CLI and container name of an isolated tab.
    container: Option<sandbox::Container>,
}

type Sessions = Arc<Mutex<HashMap<u32, Arc<Session>>>>;

const ZSH_INTEGRATION: &str = include_str!("../shell-integration/integration.zsh");
const BASH_INTEGRATION: &str = include_str!("../shell-integration/integration.bash");

/// Writes the shell integration scripts into `dir`: zsh needs its file named `.zshenv`
/// inside the folder that becomes ZDOTDIR.
pub fn install_shell_integration(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(".zshenv"), ZSH_INTEGRATION)?;
    std::fs::write(dir.join("integration.bash"), BASH_INTEGRATION)
}

/// Builds an image in the tab, where its output shows, then becomes `docker run`. A failed
/// build waits, because the tab closes with its program.
const BUILD_THEN_RUN: &str = r#"d=$1 network=$2 tag=$3 file=$4 context=$5; shift 5
"$d" build --force-rm --network "$network" -t "$tag" -f "$file" "$context" || {
  printf '\ntine: the devcontainer did not build. Press Enter to close this tab. '
  read -r _; exit 1; }
exec "$d" "$@""#;

#[derive(Default)]
pub struct PtyManager {
    sessions: Sessions,
    next_id: AtomicU32,
    /// Folder from `install_shell_integration`; `None` starts plain login shells.
    integration_dir: Option<PathBuf>,
}

fn default_shell() -> String {
    match std::env::var("SHELL") {
        Ok(s) if !s.is_empty() => s,
        _ if cfg!(target_os = "macos") => "/bin/zsh".into(),
        _ => "/bin/bash".into(),
    }
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

impl PtyManager {
    pub fn new(integration_dir: Option<PathBuf>) -> Self {
        Self {
            integration_dir,
            ..Self::default()
        }
    }

    /// Starts the user's login shell. `on_data` receives output batched to at most
    /// every 8 ms or 64 KB; `on_exit` runs once, after the last output, with the exit code.
    /// `token` goes to the shell integration, which signs its prompt marks with it.
    /// With `sandbox`, the shell runs restricted or isolated (see `sandbox`) and `cwd` is required.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        &self,
        shell: Option<String>,
        cwd: Option<String>,
        token: Option<String>,
        sandbox: Option<Sandbox>,
        cols: u16,
        rows: u16,
        on_data: impl FnMut(Vec<u8>) + Send + 'static,
        on_exit: impl FnOnce(u32, Option<i32>) + Send + 'static,
    ) -> Result<u32, AppError> {
        let shell = shell
            .filter(|s| !s.is_empty())
            .unwrap_or_else(default_shell);
        self.spawn_shell(&shell, cwd, token, sandbox, cols, rows, on_data, on_exit)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_shell(
        &self,
        shell: &str,
        cwd: Option<String>,
        token: Option<String>,
        sandbox: Option<Sandbox>,
        cols: u16,
        rows: u16,
        mut on_data: impl FnMut(Vec<u8>) + Send + 'static,
        on_exit: impl FnOnce(u32, Option<i32>) + Send + 'static,
    ) -> Result<u32, AppError> {
        // Never fall back to the home folder for a sandboxed tab: that would expose everything.
        let sandboxed = || {
            let home = std::env::var_os("HOME")
                .ok_or_else(|| AppError::new("sandbox", "HOME is not set"))?;
            let dir = cwd
                .as_deref()
                .ok_or_else(|| AppError::new("sandbox", "a sandboxed tab needs a folder"))?;
            Ok::<_, AppError>((home, dir))
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut notice = String::new();
        let mut container = None;
        let mut cmd = match sandbox {
            None => CommandBuilder::new(shell),
            Some(Sandbox::Isolated(iso)) => {
                let (home, dir) = sandboxed()?;
                let docker = sandbox::docker().ok_or_else(|| {
                    AppError::new(
                        "sandbox",
                        "an isolated tab needs Docker (Colima, OrbStack or Docker Desktop)",
                    )
                })?;
                let mut iso = iso;
                let keep_as = iso.keep.then(|| sandbox::keep_image(Path::new(dir)));
                if let Some(saved) = keep_as
                    .as_ref()
                    .filter(|i| sandbox::image_exists(&docker, i))
                {
                    iso.image = saved.clone();
                    iso.devcontainer = false;
                }
                let mut build = None;
                if iso.devcontainer {
                    match devcontainer::load(Path::new(dir))? {
                        Some(Dev::Image(image)) => iso.image = image,
                        Some(Dev::Build {
                            dockerfile,
                            context,
                        }) => {
                            iso.image = sandbox::dev_image(Path::new(dir));
                            build = Some((dockerfile, context));
                        }
                        None => {}
                    }
                }
                // Docker would refuse to start the tab over a port another one has.
                iso.ports.retain(|port| {
                    let free = std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok();
                    if !free && iso.network {
                        notice += &format!(
                            "tine: port {port} is in use, so this tab does not publish it\r\n"
                        );
                    }
                    free
                });
                let (args, name) = sandbox::isolated_args(
                    Path::new(dir),
                    Path::new(&home),
                    self.integration_dir.as_deref(),
                    &iso,
                )?;
                let mut c = match build {
                    None => CommandBuilder::new(&docker),
                    Some((dockerfile, context)) => {
                        let mut c = CommandBuilder::new("/bin/sh");
                        c.args(["-c", BUILD_THEN_RUN, "sh"]);
                        c.arg(&docker);
                        c.args([if iso.network { "default" } else { "none" }, &iso.image]);
                        c.arg(dockerfile);
                        c.arg(context);
                        c
                    }
                };
                c.args(args);
                // Passed by name in `isolated_args`, so the value never shows on a command line.
                if let Some(token) = &iso.caio {
                    c.env("CAIO_HTTP_TOKEN", token);
                }
                container = Some(sandbox::Container {
                    docker,
                    name,
                    keep_as,
                });
                c
            }
            Some(Sandbox::Restricted(mut policy)) => {
                let (home, dir) = sandboxed()?;
                policy.tab = Some(id);
                policy.deny_write.extend(self.integration_dir.clone());
                let prefix = sandbox::wrapper(Path::new(dir), Path::new(&home), &policy)?;
                let mut c = CommandBuilder::new(&prefix[0]);
                c.args(&prefix[1..]);
                c.arg(shell);
                for (k, v) in &policy.env {
                    c.env(k, v);
                }
                c
            }
        };
        let pair = native_pty_system()
            .openpty(size(cols, rows))
            .map_err(AppError::io)?;

        // Always a login shell (bash emulates it in its integration script): apps started
        // from Finder get a minimal environment otherwise. Integration never edits dotfiles.
        let name = Path::new(shell)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        // An isolated tab's shell is the container's bash, set up in `isolated_args`.
        let integration = self
            .integration_dir
            .as_ref()
            .filter(|_| container.is_none());
        match (integration, name) {
            (Some(dir), "zsh") => {
                cmd.arg("-l");
                match std::env::var_os("ZDOTDIR") {
                    Some(user) => cmd.env("TINE_USER_ZDOTDIR", user),
                    None => cmd.env_remove("TINE_USER_ZDOTDIR"),
                }
                cmd.env("ZDOTDIR", dir);
            }
            (Some(dir), "bash") => {
                cmd.arg("--rcfile");
                cmd.arg(dir.join("integration.bash"));
                cmd.arg("-i");
            }
            _ if container.is_some() => {}
            _ => cmd.arg("-l"),
        }
        if let Some(dir) = cwd.or_else(|| std::env::var("HOME").ok()) {
            cmd.cwd(dir);
        }
        // The integration reads the token into an unexported variable and drops it from the
        // environment, so programs run in the shell cannot forge marks. Never inherit one.
        match token {
            Some(t)
                if !t.is_empty()
                    && t.len() <= 64
                    && t.bytes().all(|b| b.is_ascii_alphanumeric()) =>
            {
                cmd.env("TINE_TOKEN", t)
            }
            Some(_) => {
                return Err(AppError::new(
                    "invalid",
                    "token must be 1 to 64 letters or digits",
                ));
            }
            None => cmd.env_remove("TINE_TOKEN"),
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", env!("CARGO_PKG_NAME"));
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        // Finder-launched apps have no LANG; without a UTF-8 locale shells mangle Unicode.
        if std::env::var_os("LANG").is_none() {
            cmd.env("LANG", "en_US.UTF-8");
        }

        let mut child = pair.slave.spawn_command(cmd).map_err(AppError::io)?;
        // The slave must be closed here, or the reader never sees EOF when the shell exits.
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().map_err(AppError::io)?;
        let writer = pair.master.take_writer().map_err(AppError::io)?;
        let session = Session {
            killer: Mutex::new(child.clone_killer()),
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            container: container.clone(),
        };
        self.sessions.lock().unwrap().insert(id, Arc::new(session));

        if !notice.is_empty() {
            on_data(notice.into_bytes());
        }
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            let mut buf = vec![0u8; FLUSH_BYTES];
            // Raw bytes only: UTF-8 sequences split across reads are decoded by xterm.js.
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });

        let sessions = self.sessions.clone();
        thread::spawn(move || {
            while let Ok(mut batch) = rx.recv() {
                let deadline = Instant::now() + FLUSH_INTERVAL;
                while batch.len() < FLUSH_BYTES {
                    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(more) => batch.extend_from_slice(&more),
                        Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
                    }
                }
                on_data(batch);
            }
            let code = child.wait().ok().map(|s| s.exit_code() as i32);
            // The shell exited on its own (kill already took the session): a kept container
            // stopped with it and is saved now.
            let exited = sessions.lock().unwrap().remove(&id).is_some();
            if let Some(c) = container.filter(|c| exited && c.keep_as.is_some()) {
                sandbox::end(&c);
            }
            on_exit(id, code);
        });

        Ok(id)
    }

    fn get(&self, id: u32) -> Result<Arc<Session>, AppError> {
        self.sessions
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| AppError::new("not_found", format!("no pty {id}")))
    }

    pub fn write(&self, id: u32, data: &[u8]) -> Result<(), AppError> {
        let session = self.get(id)?;
        let mut w = session.writer.lock().unwrap();
        w.write_all(data)?;
        w.flush()?;
        Ok(())
    }

    pub fn resize(&self, id: u32, cols: u16, rows: u16) -> Result<(), AppError> {
        self.get(id)?
            .master
            .lock()
            .unwrap()
            .resize(size(cols, rows))
            .map_err(AppError::io)
    }

    pub fn kill(&self, id: u32) -> Result<(), AppError> {
        let session = self
            .sessions
            .lock()
            .unwrap()
            .remove(&id)
            .ok_or_else(|| AppError::new("not_found", format!("no pty {id}")))?;
        if let Some(c) = &session.container {
            sandbox::end(c);
            // Removing the container ends the docker CLI too, so it may be gone already.
            let _ = session.killer.lock().unwrap().kill();
            return Ok(());
        }
        // Dropping the session afterwards closes the master, which hangs up the foreground job too.
        session.killer.lock().unwrap().kill()?;
        Ok(())
    }

    pub fn kill_all(&self) {
        let ids: Vec<u32> = self.sessions.lock().unwrap().keys().copied().collect();
        for id in ids {
            let _ = self.kill(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    struct Spawned {
        mgr: PtyManager,
        id: u32,
        out: Receiver<Vec<u8>>,
        exit: Receiver<Option<i32>>,
    }

    fn spawn() -> Spawned {
        let mgr = PtyManager::default();
        let (out_tx, out) = mpsc::channel();
        let (exit_tx, exit) = mpsc::channel();
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let id = mgr
            .spawn(
                None,
                Some(cwd),
                None,
                None,
                80,
                24,
                move |b| {
                    let _ = out_tx.send(b);
                },
                move |_, c| {
                    let _ = exit_tx.send(c);
                },
            )
            .expect("spawn");
        Spawned { mgr, id, out, exit }
    }

    /// Reads output until `needle` appears; the echoed command line is excluded by
    /// building the expected text with shell arithmetic.
    fn wait_for(out: &Receiver<Vec<u8>>, needle: &str) -> String {
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(b) = out.recv_timeout(Duration::from_millis(200)) {
                seen.extend(b);
                let text = String::from_utf8_lossy(&seen);
                if text.contains(needle) {
                    return text.into_owned();
                }
            }
        }
        panic!(
            "timed out waiting for {needle:?}; got {:?}",
            String::from_utf8_lossy(&seen)
        );
    }

    #[test]
    fn spawn_and_write_round_trip() {
        let s = spawn();
        s.mgr.write(s.id, b"echo tine_$((40+2))\r").unwrap();
        wait_for(&s.out, "tine_42");
        s.mgr.kill(s.id).unwrap();
    }

    #[test]
    fn shell_has_terminal_env() {
        let s = spawn();
        s.mgr
            .write(s.id, b"echo \"T=$TERM C=$COLORTERM\"_$((1+1))\r")
            .unwrap();
        wait_for(&s.out, "T=xterm-256color C=truecolor_2");
        s.mgr.kill(s.id).unwrap();
    }

    #[test]
    fn resize_changes_tty_size() {
        let s = spawn();
        s.mgr.resize(s.id, 100, 40).unwrap();
        s.mgr.write(s.id, b"stty size\r").unwrap();
        wait_for(&s.out, "40 100");
        s.mgr.kill(s.id).unwrap();
    }

    #[test]
    fn shell_exit_reports_code_and_removes_session() {
        let s = spawn();
        s.mgr.write(s.id, b"exit 3\r").unwrap();
        let code = s
            .exit
            .recv_timeout(Duration::from_secs(15))
            .expect("exit callback");
        assert_eq!(code, Some(3));
        assert_eq!(s.mgr.write(s.id, b"x").unwrap_err().code, "not_found");
    }

    fn osc7_reported_by(shell: &str) {
        if !Path::new(shell).exists() {
            eprintln!("skipping: {shell} not installed");
            return;
        }
        let dir = crate::fs::tests::TempDir::new();
        install_shell_integration(&dir.0).unwrap();
        let mgr = PtyManager::new(Some(dir.0.clone()));
        let (tx, out) = mpsc::channel();
        let id = mgr
            .spawn_shell(
                shell,
                None,
                Some("t0k3n".into()),
                None,
                80,
                24,
                move |b| {
                    let _ = tx.send(b);
                },
                |_, _| {},
            )
            .unwrap();
        mgr.write(id, b"cd /usr\r").unwrap();
        let text = wait_for(&out, "/usr\x1b\\");
        assert!(text.contains("\x1b]7;file://"), "no OSC 7 in {text:?}");
        assert!(
            text.contains("\x1b]133;A;tine=t0k3n\x07"),
            "no signed prompt mark in {text:?}"
        );

        // A failing command: its text (`;` encoded), the start mark, then the end mark with
        // exit code 3, all signed.
        mgr.write(id, b"false;(exit 3)\r").unwrap();
        let text = wait_for(&out, "\x1b]133;D;3;tine=t0k3n\x07");
        assert!(
            text.contains("\x1b]633;E;false%3B(exit 3);tine=t0k3n\x07\x1b]133;C;tine=t0k3n\x07"),
            "no command marks in {text:?}"
        );

        // Programs run in the shell do not see the token.
        mgr.write(id, b"sh -c 'echo T=$TINE_TOKEN=T'\r").unwrap();
        wait_for(&out, "T==T");
        mgr.kill(id).unwrap();
    }

    #[test]
    fn zsh_integration_reports_cwd() {
        osc7_reported_by("/bin/zsh");
    }

    #[test]
    fn bash_integration_reports_cwd() {
        osc7_reported_by("/bin/bash");
    }

    /// Runs `script` in a restricted zsh started in `cwd` and returns its output.
    #[cfg(target_os = "macos")]
    fn restricted(cwd: &Path, policy: sandbox::Policy, script: &str, done: &str) -> String {
        let mgr = PtyManager::default();
        let (tx, out) = mpsc::channel();
        let id = mgr
            .spawn_shell(
                "/bin/zsh",
                Some(cwd.to_string_lossy().into_owned()),
                None,
                Some(Sandbox::Restricted(policy)),
                200,
                24,
                move |b| {
                    let _ = tx.send(b);
                },
                |_, _| {},
            )
            .unwrap();
        mgr.write(id, format!("{script}\r").as_bytes()).unwrap();
        let text = wait_for(&out, done);
        mgr.kill(id).unwrap();
        text
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn restricted_shell_writes_only_where_allowed() {
        use crate::fs::tests::TempDir;
        let (cwd, extra, outside, secret, settings) = (
            TempDir::new(),
            TempDir::new(),
            TempDir::new(),
            TempDir::new(),
            TempDir::new(),
        );
        std::fs::write(secret.path("key"), "s3cret").unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&cwd.0)
            .status();
        assert!(git.unwrap().success());
        // Two local servers; only the first is listed in local_ports.
        let serve = || {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            thread::spawn(move || {
                for mut c in l.incoming().flatten() {
                    let _ = c.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n");
                }
            });
            port
        };
        let (open_port, closed_port) = (serve(), serve());
        // As in the app: HOME is the tab's private home (see sandbox::prepare_home).
        let private_home = TempDir::new();
        let home_probe = PathBuf::from(std::env::var("HOME").unwrap())
            .join(format!("tine-sandbox-probe-{}", std::process::id()));
        let policy = sandbox::Policy {
            writable: vec![extra.0.clone(), private_home.0.clone()],
            deny_read: vec![secret.0.clone()],
            deny_write: vec![settings.0.clone()],
            network: false,
            local_ports: vec![open_port],
            env: vec![
                ("TINE_PROBE".into(), "on".into()),
                ("HOME".into(), private_home.0.clone().into()),
            ],
            ..sandbox::Policy::default()
        };
        // Each probe prints <name>=<exit code>; `ok` is built with arithmetic so the echoed
        // command line never matches.
        let q = |p: &Path| format!("'{}'", p.display());
        let script = [
            format!("touch {} 2>/dev/null; echo cwd=$?", q(&cwd.path("a"))),
            format!("touch {} 2>/dev/null; echo extra=$?", q(&extra.path("a"))),
            format!(
                "touch {} 2>/dev/null; echo outside=$?",
                q(&outside.path("a"))
            ),
            format!("touch {} 2>/dev/null; echo home=$?", q(&home_probe)),
            format!(
                "touch {} 2>/dev/null; echo settings=$?",
                q(&settings.path("a"))
            ),
            format!(
                "cat {} >/dev/null 2>&1; echo secret=$?",
                q(&secret.path("key"))
            ),
            "touch .git/hooks/pre-commit 2>/dev/null; echo hook=$?".into(),
            "git config --local x.y 1 2>/dev/null; echo gitconfig=$?".into(),
            // A repo made in the sandbox is its own: init, its config and hooks all work.
            "git init -q sub && git -C sub config x.y 1 && touch sub/.git/hooks/h; echo newrepo=$?".into(),
            "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m t 2>/dev/null; echo commit=$?".into(),
            "/usr/bin/open -g /nonexistent 2>/dev/null; echo open=$?".into(),
            "/usr/bin/osascript -e 1 >/dev/null 2>&1; echo osa=$?".into(),
            "curl -s -m 3 -o /dev/null http://1.1.1.1 2>/dev/null; echo net=$?".into(),
            format!("curl -s -m 3 -o /dev/null http://127.0.0.1:{open_port}/ 2>/dev/null; echo localport=$?"),
            format!("curl -s -m 3 -o /dev/null http://127.0.0.1:{closed_port}/ 2>/dev/null; echo otherport=$?"),
            "[ \"$TINE_PROBE\" = on ]; echo env=$?".into(),
            "touch ~/.made-by-sandbox; echo ownhome_=$?".into(),
            "/usr/bin/security list-keychains >/dev/null 2>&1; echo keychain=$?".into(),
        ]
        .join("\n");
        // A file, because a long line overflows the terminal's input buffer (1 KB on macOS).
        std::fs::write(cwd.path("probe.sh"), script).unwrap();
        let text = restricted(
            &cwd.0,
            policy,
            "source ./probe.sh; echo ok_$((40+2))",
            "ok_42",
        );
        let _ = std::fs::remove_file(&home_probe);
        let code = |name: &str| {
            let start = text
                .rfind(&format!("{name}="))
                .unwrap_or_else(|| panic!("no {name} in {text:?}"));
            text[start + name.len() + 1..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        };
        assert!(!text.contains("locking failed"), "{text:?}");
        assert_eq!(code("cwd"), "0");
        assert_eq!(code("extra"), "0");
        assert_eq!(code("commit"), "0");
        assert_eq!(code("env"), "0");
        assert_eq!(code("localport"), "0");
        assert_eq!(code("newrepo"), "0");
        assert_eq!(code("ownhome_"), "0");
        assert!(private_home.path(".made-by-sandbox").exists());
        for denied in [
            "outside",
            "home",
            "settings",
            "secret",
            "hook",
            "gitconfig",
            "open",
            "osa",
            "net",
            "otherport",
            "keychain",
        ] {
            assert_ne!(code(denied), "0", "{denied} should be denied: {text:?}");
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn blocked_things_are_reported_with_their_tab() {
        use crate::fs::tests::TempDir;
        let (cwd, outside) = (TempDir::new(), TempDir::new());
        let (tx, seen) = mpsc::channel();
        crate::blocked::watch(move |id, b| {
            let _ = tx.send((id, b));
        })
        .unwrap();
        let mgr = PtyManager::default();
        let id = mgr
            .spawn_shell(
                "/bin/zsh",
                Some(cwd.0.to_string_lossy().into_owned()),
                None,
                Some(Sandbox::Restricted(sandbox::Policy::default())),
                80,
                24,
                |_| {},
                |_, _| {},
            )
            .unwrap();
        // `log stream` takes a moment to start, and reports nothing from before; new names,
        // because the kernel leaves out repeats.
        let found = (0..40).any(|n| {
            let target = outside.path(&format!("probe{n}"));
            mgr.write(id, format!("touch '{}'\r", target.display()).as_bytes())
                .unwrap();
            thread::sleep(Duration::from_millis(500));
            seen.try_iter().any(|(tab, b)| {
                tab == id
                    && b.process == "touch"
                    && b.operation.starts_with("file-write")
                    && b.target.contains("probe")
            })
        });
        mgr.kill(id).unwrap();
        assert!(found, "no report of a blocked write");
    }

    #[test]
    fn restricted_shell_refuses_home_and_a_missing_folder() {
        let mgr = PtyManager::default();
        let home = std::env::var("HOME").unwrap();
        for cwd in [Some(home), None] {
            let err = mgr
                .spawn_shell(
                    "/bin/zsh",
                    cwd,
                    None,
                    Some(Sandbox::Restricted(sandbox::Policy::default())),
                    80,
                    24,
                    |_| {},
                    |_, _| {},
                )
                .unwrap_err();
            assert_eq!(err.code, "sandbox");
        }
    }

    /// Needs a running Docker; skipped otherwise. The folder is under target/ because Docker
    /// VMs such as Colima share the home folder, not the system temp folder.
    #[test]
    fn isolated_shell_sees_only_its_folder_and_is_removed_on_kill() {
        let Some(docker) = sandbox::docker().filter(|d| {
            std::process::Command::new(d)
                .args(["info"])
                .output()
                .is_ok_and(|o| o.status.success())
        }) else {
            eprintln!("skipping: Docker is not running");
            return;
        };
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("isolated-test-{}", std::process::id()));
        std::fs::create_dir_all(cwd.join(".git/hooks")).unwrap();
        let integration_dir = cwd.join("integration");
        install_shell_integration(&integration_dir).unwrap();
        let mgr = PtyManager::new(Some(integration_dir));
        let (tx, out) = mpsc::channel();
        let iso = sandbox::Isolated {
            image: crate::settings::SANDBOX_IMAGE.into(),
            network: false,
            keep: false,
            caio: None,
            memory: Some("256m".into()),
            cpus: Some(1.5),
            ports: vec![],
            devcontainer: false,
        };
        let id = mgr
            .spawn_shell(
                "/bin/zsh",
                Some(cwd.to_string_lossy().into_owned()),
                Some("t0k3n".into()),
                Some(Sandbox::Isolated(iso)),
                200,
                24,
                move |b| {
                    let _ = tx.send(b);
                },
                |_, _| {},
            )
            .unwrap();
        std::fs::write(
            cwd.join("probe.sh"),
            [
                "touch /work/made-inside; echo work=$?",
                "ls /Users >/dev/null 2>&1; echo users=$?",
                "touch .git/hooks/pre-commit 2>/dev/null; echo hook=$?",
                "(echo > /dev/tcp/1.1.1.1/80) 2>/dev/null; echo net=$?",
                // cargo sets CARGO for tests; the container must not inherit it.
                "[ -z \"${CARGO+x}\" ]; echo env=$?",
                "[ -z \"${TINE_TOKEN+x}\" ]; echo token=$?",
                "[ \"$(id -u)\" = 0 ]; echo root=$?",
                "[ \"$(cat /sys/fs/cgroup/pids.max)\" = 4096 ]; echo pids=$?",
                "[ \"$(cat /sys/fs/cgroup/memory.max)\" = 268435456 ]; echo memory=$?",
                "[ \"$(cat /sys/fs/cgroup/memory.swap.max)\" = 0 ]; echo swap=$?",
                "[ \"$(cat /sys/fs/cgroup/cpu.max)\" = '150000 100000' ]; echo cpu=$?",
                "grep -q 'NoNewPrivs:.*1' /proc/self/status; echo nnp=$?",
            ]
            .join("\n"),
        )
        .unwrap();
        // Cold image pulls are slow: wait for the first prompt, which reports /work via OSC 7.
        wait_for(&out, "/work\x1b\\");
        mgr.write(id, b"source ./probe.sh; echo ok_$((40+2))\r")
            .unwrap();
        let text = wait_for(&out, "ok_42");
        let code = |name: &str| {
            let start = text
                .rfind(&format!("{name}="))
                .unwrap_or_else(|| panic!("no {name} in {text:?}"));
            text[start + name.len() + 1..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        };
        for zero in [
            "work", "env", "token", "root", "pids", "memory", "swap", "cpu", "nnp",
        ] {
            assert_eq!(code(zero), "0", "{zero}: {text:?}");
        }
        for denied in ["users", "hook", "net"] {
            assert_ne!(code(denied), "0", "{denied} should be denied: {text:?}");
        }
        assert!(cwd.join("made-inside").exists());

        let name = mgr.get(id).unwrap().container.clone().unwrap().name;
        mgr.kill(id).unwrap();
        let left = std::process::Command::new(&docker)
            .args(["ps", "-aq", "--filter", &format!("name=^{name}$")])
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&cwd);
        assert!(left.stdout.is_empty(), "container {name} still exists");

        // A container whose tine is gone (pid 999999 is above macOS's limit) is swept.
        let orphan = std::process::Command::new(&docker)
            .args(["run", "-d", "--label", "tine.owner=999999"])
            .args([crate::settings::SANDBOX_IMAGE, "sleep", "60"])
            .output()
            .unwrap();
        let id = String::from_utf8_lossy(&orphan.stdout).trim().to_string();
        assert!(!id.is_empty(), "{orphan:?}");
        sandbox::sweep(&docker);
        let left = std::process::Command::new(&docker)
            .args(["ps", "-aq", "--no-trunc", "--filter", &format!("id={id}")])
            .output()
            .unwrap();
        assert!(left.stdout.is_empty(), "orphan {id} was not swept");
    }

    /// Needs a running Docker and, for its perl, the image to have it (debian:stable-slim does).
    #[test]
    fn isolated_tab_publishes_free_ports_on_localhost() {
        if !sandbox::docker().is_some_and(|d| {
            std::process::Command::new(d)
                .arg("info")
                .output()
                .is_ok_and(|o| o.status.success())
        }) {
            eprintln!("skipping: Docker is not running");
            return;
        }
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("ports-test-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        let pick = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = pick();
        let taken_port = taken.local_addr().unwrap().port();
        let port = pick().local_addr().unwrap().port();
        std::fs::write(
            cwd.join("serve.pl"),
            "use IO::Socket::INET; my $s = IO::Socket::INET->new(Listen => 5, LocalAddr => '0.0.0.0', LocalPort => shift, ReuseAddr => 1) or die;\
             print \"up_\", 40 + 2, \"\\n\"; while (my $c = $s->accept) { print $c \"from-the-tab\"; close $c }",
        )
        .unwrap();
        let mgr = PtyManager::default();
        let (tx, out) = mpsc::channel();
        let iso = sandbox::Isolated {
            image: crate::settings::SANDBOX_IMAGE.into(),
            network: true,
            keep: false,
            caio: None,
            memory: None,
            cpus: None,
            ports: vec![taken_port, port],
            devcontainer: false,
        };
        let id = mgr
            .spawn_shell(
                "/bin/zsh",
                Some(cwd.to_string_lossy().into_owned()),
                None,
                Some(Sandbox::Isolated(iso)),
                200,
                24,
                move |b| {
                    let _ = tx.send(b);
                },
                |_, _| {},
            )
            .unwrap();
        mgr.write(id, format!("perl serve.pl {port}\r").as_bytes())
            .unwrap();
        let text = wait_for(&out, "up_42");
        assert!(
            text.contains(&format!("port {taken_port} is in use")),
            "{text:?}"
        );
        // Docker's VM takes a moment to forward a new port.
        let mut got = String::new();
        for _ in 0..40 {
            got.clear();
            if let Ok(mut c) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                let _ = c.read_to_string(&mut got);
            }
            if !got.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }
        mgr.kill(id).unwrap();
        let _ = std::fs::remove_dir_all(&cwd);
        assert_eq!(got, "from-the-tab");
    }

    /// The folder's Dockerfile is built in the tab; one that fails says so and waits.
    #[test]
    fn isolated_tab_builds_the_folders_devcontainer() {
        let Some(docker) = sandbox::docker().filter(|d| {
            std::process::Command::new(d)
                .arg("info")
                .output()
                .is_ok_and(|o| o.status.success())
        }) else {
            eprintln!("skipping: Docker is not running");
            return;
        };
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("dev-test-{}", std::process::id()));
        std::fs::create_dir_all(cwd.join(".devcontainer")).unwrap();
        std::fs::write(
            cwd.join(".devcontainer/devcontainer.json"),
            "{ \"build\": { \"dockerfile\": \"Dockerfile\" }, } // x",
        )
        .unwrap();
        let mgr = PtyManager::default();
        let open = |dockerfile: &str| {
            std::fs::write(
                cwd.join(".devcontainer/Dockerfile"),
                format!("FROM {}\n{dockerfile}\n", crate::settings::SANDBOX_IMAGE),
            )
            .unwrap();
            let (tx, out) = mpsc::channel();
            let iso = sandbox::Isolated {
                image: "unused".into(),
                network: false,
                keep: false,
                caio: None,
                memory: None,
                cpus: None,
                ports: vec![],
                devcontainer: true,
            };
            let id = mgr
                .spawn_shell(
                    "/bin/zsh",
                    Some(cwd.to_string_lossy().into_owned()),
                    None,
                    Some(Sandbox::Isolated(iso)),
                    200,
                    24,
                    move |b| {
                        let _ = tx.send(b);
                    },
                    |_, _| {},
                )
                .unwrap();
            (id, out)
        };
        let (id, out) = open(
            "RUN echo built > /made-by-build; if timeout 5 bash -c 'echo > /dev/tcp/1.1.1.1/80'; then exit 1; fi",
        );
        mgr.write(id, b"cat /made-by-build; echo ok_$((40+2))\r")
            .unwrap();
        let text = wait_for(&out, "ok_42");
        assert!(text.contains("\rbuilt\r"), "{text:?}");
        mgr.kill(id).unwrap();
        let (id, out) = open("RUN exit 3");
        wait_for(&out, "did not build");
        mgr.kill(id).unwrap();
        let _ = std::process::Command::new(docker)
            .args(["rmi", "-f", &sandbox::dev_image(&cwd)])
            .output();
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Kept isolated tabs: what a tab installs outside /work is there in the next one,
    /// whether the tab was closed or its shell exited. Needs a running Docker.
    #[test]
    fn kept_isolated_tab_keeps_what_was_installed() {
        let Some(docker) = sandbox::docker().filter(|d| {
            std::process::Command::new(d)
                .arg("info")
                .output()
                .is_ok_and(|o| o.status.success())
        }) else {
            eprintln!("skipping: Docker is not running");
            return;
        };
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("keep-test-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        let mgr = PtyManager::default();
        let open = || {
            let (tx, out) = mpsc::channel();
            let (exit_tx, exit) = mpsc::channel();
            let iso = sandbox::Isolated {
                image: crate::settings::SANDBOX_IMAGE.into(),
                network: false,
                keep: true,
                caio: None,
                memory: None,
                cpus: None,
                ports: vec![],
                devcontainer: false,
            };
            let id = mgr
                .spawn_shell(
                    "/bin/zsh",
                    Some(cwd.to_string_lossy().into_owned()),
                    None,
                    Some(Sandbox::Isolated(iso)),
                    200,
                    24,
                    move |b| {
                        let _ = tx.send(b);
                    },
                    move |_, c| {
                        let _ = exit_tx.send(c);
                    },
                )
                .unwrap();
            (id, out, exit)
        };
        // First tab: install something outside /work, then close the tab.
        let (id, out, _) = open();
        mgr.write(id, b"touch /root/closed; echo a_$((1+1))\r")
            .unwrap();
        wait_for(&out, "a_2");
        mgr.kill(id).unwrap();
        // Second tab sees it; this one ends by exiting its shell.
        let (id, out, exit) = open();
        mgr.write(
            id,
            b"ls /root/closed && touch /root/exited; echo b_$((1+1))\r",
        )
        .unwrap();
        let text = wait_for(&out, "b_2");
        assert!(!text.contains("No such file"), "{text:?}");
        mgr.write(id, b"exit\r").unwrap();
        exit.recv_timeout(Duration::from_secs(30)).unwrap();
        // Third tab sees both.
        let (id, out, _) = open();
        mgr.write(
            id,
            b"ls /root/closed /root/exited >/dev/null 2>&1; echo c=$?_$((1+1))\r",
        )
        .unwrap();
        let text = wait_for(&out, "_2");
        mgr.kill(id).unwrap();
        let image = sandbox::keep_image(&cwd);
        sandbox::forget(&docker, &cwd).unwrap();
        let _ = std::fs::remove_dir_all(&cwd);
        assert!(text.contains("c=0_2"), "{text:?}");
        assert!(
            !sandbox::image_exists(&docker, &image),
            "forget leaves {image}"
        );
    }

    /// An isolated tab reaches Caio, and only Caio, with its network off; with it on, the
    /// internet too. Needs Docker and TINE_TEST_CAIO (a running CompactAIO checkout).
    #[test]
    fn isolated_tab_reaches_caio_but_not_its_database() {
        let (Some(dir), Some(docker)) = (std::env::var_os("TINE_TEST_CAIO"), sandbox::docker())
        else {
            eprintln!("skipping: TINE_TEST_CAIO is not set");
            return;
        };
        let caio = crate::caio::Caio::load(Path::new(&dir)).unwrap();
        caio.share_with_containers(&docker).unwrap();
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("caio-net-test-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            cwd.join("probe.sh"),
            [
                "body='{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}'",
                "exec 3<>/dev/tcp/caio/3920",
                "printf 'POST /mcp HTTP/1.0\\r\\nHost: caio:3920\\r\\nAuthorization: Bearer %s\\r\\nContent-Type: application/json\\r\\nAccept: application/json, text/event-stream\\r\\nContent-Length: %s\\r\\n\\r\\n%s' \"$CAIO_HTTP_TOKEN\" \"${#body}\" \"$body\" >&3",
                "grep -q search_docs <&3; echo caio=$?",
                "[ \"$CAIO_MCP_URL\" = http://caio:3920/mcp ]; echo url=$?",
                "(echo > /dev/tcp/db/5432) 2>/dev/null; echo db=$?",
                "(echo > /dev/tcp/1.1.1.1/80) 2>/dev/null; echo net=$?",
            ]
            .join("\n"),
        )
        .unwrap();
        let mgr = PtyManager::default();
        for network in [false, true] {
            let (tx, out) = mpsc::channel();
            let iso = sandbox::Isolated {
                image: crate::settings::SANDBOX_IMAGE.into(),
                network,
                keep: false,
                caio: Some(caio.token().to_string()),
                memory: None,
                cpus: None,
                ports: vec![],
                devcontainer: false,
            };
            let id = mgr
                .spawn_shell(
                    "/bin/zsh",
                    Some(cwd.to_string_lossy().into_owned()),
                    None,
                    Some(Sandbox::Isolated(iso)),
                    200,
                    24,
                    move |b| {
                        let _ = tx.send(b);
                    },
                    |_, _| {},
                )
                .unwrap();
            mgr.write(id, b"source ./probe.sh; echo ok_$((40+2))\r")
                .unwrap();
            let text = wait_for(&out, "ok_42");
            mgr.kill(id).unwrap();
            let code = |name: &str| {
                let start = text
                    .rfind(&format!("{name}="))
                    .unwrap_or_else(|| panic!("no {name} in {text:?}"));
                text[start + name.len() + 1..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            };
            assert_eq!(code("caio"), "0", "network={network}: {text:?}");
            assert_eq!(code("url"), "0");
            assert_ne!(code("db"), "0", "Caio's database must stay out of reach");
            assert_eq!(
                code("net") == "0",
                network,
                "internet only with the network on: {text:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn kill_ends_shell_and_forgets_it() {
        let s = spawn();
        s.mgr.kill(s.id).unwrap();
        s.exit
            .recv_timeout(Duration::from_secs(15))
            .expect("exit callback after kill");
        assert_eq!(s.mgr.write(s.id, b"x").unwrap_err().code, "not_found");
        assert_eq!(s.mgr.resize(s.id, 10, 10).unwrap_err().code, "not_found");
        assert_eq!(s.mgr.kill(s.id).unwrap_err().code, "not_found");
    }
}
