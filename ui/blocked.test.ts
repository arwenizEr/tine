import { test } from "node:test";
import assert from "node:assert/strict";
import { blockedMarkdown } from "./blocked.ts";

const b = (operation: string, target: string, process = "tool") => ({ operation, target, process });

test("blockedMarkdown says what would allow each thing, grouped", () => {
  const md = blockedMarkdown("/p", [
    b("file-write-create", "/out/a"),
    b("file-write-data", "/out/b"),
    b("file-write-create", "/p/.git/hooks/pre-commit"),
    b("file-write-create", "/p/.git/config.lock"),
    b("file-read-data", "/h/.ssh/id"),
    b("process-exec*", "/usr/bin/security", "gh"),
    b("network-outbound", "remote:*:80"),
    b("network-outbound", "/var/run/docker.sock"),
    b("process-exec*", "/usr/bin/open"),
  ]);
  assert.match(md, /writable = .*\n\n```text\nfile-write-create {2}\/out\/a {2}\(tool\)\nfile-write-data {2}\/out\/b/);
  assert.match(md, /your normal git would run it later\.\n\n```text\n.*pre-commit.*\n.*config\.lock/);
  assert.match(md, /secrets = true.*\n\n```text\nprocess-exec\* {2}\/usr\/bin\/security {2}\(gh\)/);
  assert.match(md, /`network = true`.*\n\n```text\nnetwork-outbound {2}remote/);
  assert.match(md, /Docker's.*\n\n```text\nnetwork-outbound {2}\/var\/run\/docker\.sock/);
  assert.match(md, /on purpose: it would act outside.*\n\n```text\nprocess-exec\* {2}\/usr\/bin\/open/);
  assert.match(blockedMarkdown("/p", []), /Nothing so far/);
});

test("a name cannot leave its code block", () => {
  const md = blockedMarkdown("/p", [b("file-write-create", "``` [x](http://evil)", "```")]);
  assert.equal(md.split("\n").filter((l) => l.startsWith("```")).length, 4);
});
