// What the sandbox blocked in a restricted tab, as Markdown. Pure, so it is tested without Tauri.
import type { Blocked } from "./ipc.ts";

const ALWAYS = "Blocked on purpose: it would act outside the sandbox.";
const SECRETS = "`secrets = true` lets restricted tabs use your keys (all of them).";

/** What would allow it, in settings.toml's `[sandbox]`. */
function advice(b: Blocked): string {
  const { operation: op, target } = b;
  if (op.startsWith("file-write")) {
    return /\/\.git\/(hooks(\/|$)|config(\.lock)?$)/.test(target)
      ? "Blocked on purpose: your normal git would run it later."
      : "`writable = [\"<folder>\"]` allows writes to a folder. tine's own settings stay read-only.";
  }
  if (op.startsWith("file-read")) return `${SECRETS} A folder from \`deny_read\` stays hidden until you take it off the list.`;
  if (target === "/usr/bin/security" || target === "com.apple.SecurityServer") return SECRETS;
  if (op.startsWith("network")) {
    return target.startsWith("/")
      ? "Local sockets stay closed, such as Docker's. `secrets = true` opens ssh-agent's."
      : "`network = true` opens the network, `allow_hosts = [\"<host>\"]` only a host, `local_ports = [<port>]` only a port on localhost.";
  }
  return ALWAYS;
}

/** Grouped by what would allow it. Names come from the sandboxed programs: only in code blocks. */
export function blockedMarkdown(root: string, list: readonly Blocked[]): string {
  const groups = new Map<string, Blocked[]>();
  for (const b of list) groups.set(advice(b), [...(groups.get(advice(b)) ?? []), b]);
  const lines = ["# Blocked by the sandbox", "", "Settings apply to tabs opened afterwards. Allow only what you expected the tool to do.", ""];
  lines.push("```text", `tab: ${JSON.stringify(root)}`, "```", "");
  for (const [how, items] of groups) {
    lines.push(how, "", "```text");
    // Each line starts with the operation, so no name can close the block.
    for (const b of items) lines.push(`${b.operation}  ${b.target}  (${b.process})`);
    lines.push("```", "");
  }
  if (list.length === 0) lines.push("Nothing so far.");
  return lines.join("\n");
}
