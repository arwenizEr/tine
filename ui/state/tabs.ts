import type { Blocked } from "../ipc.ts";
import { signal } from "../signal.ts";

/**
 * A terminal tab. `cwd` comes from the shell's OSC 7 reports; null until the first prompt.
 * `activity`: busy while output streams, attention when a busy tab went quiet (or rang the
 * bell) while you were looking elsewhere, waiting when a program asked for permission.
 */
export type Activity = "idle" | "busy" | "attention" | "waiting";
/**
 * `sandbox`: a restricted or isolated tab (see core/src/sandbox.rs) and the folder it may
 * write to, fixed when the tab opened. Never taken from `cwd`, which the sandboxed shell
 * can report as anything. An isolated tab sees that folder as /work.
 */
export type SandboxKind = "restricted" | "isolated";
export type TabSandbox = { kind: SandboxKind; root: string };
/** `blocked`: what the sandbox kept a restricted tab from doing, each thing once. */
export type Tab = { id: number; title: string; cwd: string | null; activity: Activity; sandbox: TabSandbox | null; blocked: readonly Blocked[] };

export const tabs = signal<Tab[]>([]);
export const activeTabId = signal<number | null>(null);
/** Two tabs shown side by side, left then right; the active one has focus. Null: one tab shown. */
export const splitPair = signal<[number, number] | null>(null);

const update = (id: number, change: Partial<Tab>) =>
  tabs.set(tabs.get().map((t) => (t.id === id ? { ...t, ...change } : t)));

export const setTabTitle = (id: number, title: string) => update(id, { title });

export function setTabCwd(id: number, cwd: string): void {
  if (tabs.get().find((t) => t.id === id)?.cwd !== cwd) update(id, { cwd });
}

export const setTabBlocked = (id: number, blocked: readonly Blocked[]) => update(id, { blocked });

export function setTabActivity(id: number, activity: Activity): void {
  if (tabs.get().find((t) => t.id === id)?.activity !== activity) update(id, { activity });
}

export const activeCwd = (): string | null => tabs.get().find((t) => t.id === activeTabId.get())?.cwd ?? null;
