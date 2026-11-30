import { caio, start as startCaio } from "../caio/index.ts";
import { commands } from "../state/commands.ts";
import { activeTabId, dropIndex, moveTab, splitPair, tabs } from "../state/tabs.ts";

/** A press that moves less than this is a click. */
const DRAG_PX = 5;

/** Renders the tab strip from state; clicks call back into the terminal panel. Dragging reorders. */
export function mountTabBar(
  root: HTMLElement,
  actions: { select(id: number): void; close(id: number): void; create(): void },
): () => void {
  const bar = document.createElement("nav");
  bar.className = "tabbar";
  root.append(bar);

  // Pointer events on the bar, not HTML drag and drop on a tab: the tabs are drawn anew on
  // every change (a busy agent, the reordering itself), which would end a drag of theirs.
  let dragging: number | null = null;
  bar.onpointerdown = (down) => {
    const target = down.target as Element;
    const pressed = target.closest<HTMLElement>(".tab");
    if (down.button !== 0 || !pressed || target.closest("button")) return;
    const id = Number(pressed.dataset.id);
    bar.onpointermove = (move) => {
      if (dragging === null) {
        if (Math.abs(move.clientX - down.clientX) < DRAG_PX) return;
        dragging = id;
        bar.setPointerCapture(down.pointerId); // only now: capturing on press would eat the click
        render();
      }
      const others = [...bar.querySelectorAll<HTMLElement>(".tab")].filter((el) => el.dataset.id !== String(id));
      moveTab(id, dropIndex(others.map((el) => el.getBoundingClientRect()), move.clientX));
    };
    const end = () => {
      bar.onpointermove = bar.onpointerup = bar.onpointercancel = bar.onpointerleave = null;
      if (dragging === null) return;
      dragging = null;
      render();
    };
    bar.onpointerup = bar.onpointercancel = end;
    // A press that leaves the bar before it became a drag is not captured, so its release is not seen.
    bar.onpointerleave = () => {
      if (dragging === null) end();
    };
  };

  const render = () => {
    const active = activeTabId.get();
    bar.replaceChildren(
      ...tabs.get().map((tab) => {
        const el = document.createElement("div");
        const shown = tab.id !== active && splitPair.get()?.includes(tab.id);
        el.className = "tab" + (tab.id === active ? " active" : shown ? " shown" : "") + (tab.id === dragging ? " dragging" : "");
        el.dataset.id = String(tab.id);
        el.title = tab.title;
        const label = document.createElement("span");
        label.className = "tab-title";
        const sb = tab.sandbox;
        label.textContent = sb ? `${sb.kind === "restricted" ? "🔒" : "📦"}${tab.blocked.length || ""} ${tab.title}` : tab.title;
        if (sb?.kind === "restricted") el.title = `${tab.title}\nRestricted: writes only to ${sb.root}${tab.blocked.length ? `\nBlocked: ${tab.blocked.length} (Show What Was Blocked, in the palette)` : ""}`;
        if (sb?.kind === "isolated") el.title = `${tab.title}\nIsolated container: sees only ${sb.root}, as /work`;
        const activity = document.createElement("span");
        activity.className = `tab-activity ${tab.activity}`;
        if (tab.activity !== "idle") {
          activity.setAttribute("role", "img");
          activity.setAttribute("aria-label", { busy: "working", attention: "needs attention", waiting: "waiting for you" }[tab.activity]);
        }
        const close = document.createElement("button");
        close.className = "tab-close";
        close.textContent = "×";
        close.setAttribute("aria-label", `Close ${tab.title}`);
        close.onclick = (e) => {
          e.stopPropagation();
          actions.close(tab.id);
        };
        el.onclick = () => actions.select(tab.id);
        el.append(activity, label, close);
        return el;
      }),
    );
    const add = document.createElement("button");
    add.className = "tab-new";
    add.textContent = "+";
    add.setAttribute("aria-label", "New tab");
    add.onclick = () => actions.create();
    const gear = Object.assign(document.createElement("button"), { className: "settings-button", textContent: "⚙ Settings" });
    gear.onclick = () => commands.openSettings();
    const web = Object.assign(document.createElement("button"), { className: "settings-button web-button", textContent: "◫ Web", title: "Show or close the web panel" });
    web.onclick = () => commands.toggleWeb();
    bar.append(add, web, gear);
    // Only once [caio] path is set: a dot that says whether the docs server answers.
    const docs = caio.get();
    if (docs?.configured) {
      const button = Object.assign(document.createElement("button"), {
        className: "settings-button docs-button",
        textContent: `${docs.up ? "●" : "○"} Docs`,
        title: docs.up ? "Search the local docs (Caio)" : "Caio is not running: click to start it",
      });
      button.onclick = () => (docs.up ? commands.searchDocs() : void startCaio());
      web.before(button);
    }
  };

  const unsubs = [tabs.subscribe(render), activeTabId.subscribe(render), splitPair.subscribe(render), caio.subscribe(render)];
  render();
  return () => {
    unsubs.forEach((u) => u());
    bar.remove();
  };
}
