//! The image a folder asks for in its devcontainer.json, for isolated tabs. Only the image or
//! Dockerfile is taken: the rest (mounts, runArgs, commands on the host) could undo the
//! isolation, and the folder is not trusted.
use crate::error::AppError;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, PartialEq)]
pub enum Dev {
    Image(String),
    Build {
        dockerfile: PathBuf,
        context: PathBuf,
    },
}

fn err(why: impl Into<String>) -> AppError {
    AppError::new("devcontainer", format!("devcontainer.json: {}", why.into()))
}

/// `path` resolved, only if it is in `root` (itself resolved): links must not lead docker to
/// read files elsewhere.
fn inside(root: &Path, path: &Path) -> Result<PathBuf, AppError> {
    let real = fs::canonicalize(path).map_err(|e| err(format!("{}: {e}", path.display())))?;
    match real.starts_with(root) {
        true => Ok(real),
        false => Err(err(format!("{} is outside the folder", path.display()))),
    }
}

/// None when the folder has no devcontainer.json, or one without an image or Dockerfile.
pub fn load(cwd: &Path) -> Result<Option<Dev>, AppError> {
    let root = fs::canonicalize(cwd)?;
    let Some(file) = [".devcontainer/devcontainer.json", ".devcontainer.json"]
        .map(|f| root.join(f))
        .into_iter()
        .find(|f| f.exists())
    else {
        return Ok(None);
    };
    let file = inside(&root, &file)?;
    // Not a pipe: reading one would hang.
    if !file.is_file() {
        return Err(err("not a file"));
    }
    let mut text = String::new();
    fs::File::open(&file)?
        .take(MAX_BYTES)
        .read_to_string(&mut text)?;
    let json: serde_json::Value =
        serde_json::from_str(&plain_json(&text)).map_err(|e| err(e.to_string()))?;
    let base = file.parent().unwrap_or(&root);
    let build = &json["build"];
    let dockerfile = build["dockerfile"]
        .as_str()
        .or(build["dockerFile"].as_str())
        .or(json["dockerFile"].as_str());
    if let Some(name) = dockerfile {
        let dockerfile = inside(&root, &base.join(name))?;
        let context = build["context"].as_str().or(json["context"].as_str());
        let context = inside(&root, &base.join(context.unwrap_or(".")))?;
        if !dockerfile.is_file() || !context.is_dir() {
            return Err(err("build needs a Dockerfile and a folder"));
        }
        return Ok(Some(Dev::Build {
            dockerfile,
            context,
        }));
    }
    match json["image"].as_str() {
        None => Ok(None),
        Some(i) if i.is_empty() || i.starts_with('-') || i.contains(char::is_whitespace) => {
            Err(err(format!("not an image name: \"{i}\"")))
        }
        Some(i) => Ok(Some(Dev::Image(i.into()))),
    }
}

/// devcontainer.json has comments and trailing commas; JSON has neither.
fn plain_json(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('/', Some('/')) => while chars.next_if(|c| *c != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                out.push(' ');
            }
            ('}' | ']', _) => {
                let kept = out.trim_end();
                if let Some(without) = kept.strip_suffix(',') {
                    out.truncate(without.len());
                }
                out.push(c);
            }
            _ => {
                in_string = c == '"';
                out.push(c);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tests::TempDir;

    fn with(json: &str) -> (TempDir, Result<Option<Dev>, AppError>) {
        let t = TempDir::new();
        fs::create_dir_all(t.path(".devcontainer")).unwrap();
        fs::write(t.path(".devcontainer/devcontainer.json"), json).unwrap();
        fs::write(t.path(".devcontainer/Dockerfile"), "FROM x").unwrap();
        let dev = load(&t.0);
        (t, dev)
    }

    #[test]
    fn reads_the_image_through_comments_and_trailing_commas() {
        let (_t, dev) = with(
            "// hi\n{ /* a \"b\" **/ \"image\": \"ghcr.io/a//b:1\", // c\n \"x\": [1, 2,], \"s\": \"/* \\\" ,}\",\n}",
        );
        assert_eq!(dev.unwrap(), Some(Dev::Image("ghcr.io/a//b:1".into())));
        assert_eq!(load(&TempDir::new().0).unwrap(), None);
        // Compose setups have neither.
        assert_eq!(with("{\"dockerComposeFile\": \"c.yml\"}").1.unwrap(), None);
    }

    #[test]
    fn a_build_stays_in_the_folder() {
        let (t, dev) = with("{\"build\": {\"dockerfile\": \"Dockerfile\", \"context\": \"..\"}}");
        let root = fs::canonicalize(&t.0).unwrap();
        assert_eq!(
            dev.unwrap(),
            Some(Dev::Build {
                dockerfile: root.join(".devcontainer/Dockerfile"),
                context: root.clone()
            })
        );
        for bad in [
            "{\"build\": {\"dockerfile\": \"/etc/hosts\"}}",
            "{\"build\": {\"dockerfile\": \"Dockerfile\", \"context\": \"../..\"}}",
            "{\"build\": {\"dockerfile\": \"missing\"}}",
            "{\"image\": \"--privileged\"}",
            "{\"image\": \"a b\"}",
            "{",
        ] {
            assert_eq!(with(bad).1.unwrap_err().code, "devcontainer", "{bad}");
        }
        // Links that lead out, for the Dockerfile and for the config itself.
        let out = TempDir::new();
        fs::write(out.path("secret"), "{\"image\": \"x\"}").unwrap();
        let json = t.path(".devcontainer/devcontainer.json");
        fs::remove_file(t.path(".devcontainer/Dockerfile")).unwrap();
        std::os::unix::fs::symlink(out.path("secret"), t.path(".devcontainer/Dockerfile")).unwrap();
        assert!(load(&t.0).is_err());
        fs::remove_file(&json).unwrap();
        std::os::unix::fs::symlink(out.path("secret"), &json).unwrap();
        assert!(load(&t.0).is_err());
    }
}
