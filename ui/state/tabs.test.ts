import { test } from "node:test";
import assert from "node:assert/strict";
import { activeTabId, dropIndex, moveActiveTab, moveTab, tabs } from "./tabs.ts";

const ids = () => tabs.get().map((t) => t.id);
const reset = () =>
  tabs.set([1, 2, 3].map((id) => ({ id, title: "", cwd: null, activity: "idle", sandbox: null, blocked: [] })));

test("moveTab puts a tab at an index, clamped; unknown tabs are ignored", () => {
  reset();
  moveTab(1, 2);
  assert.deepEqual(ids(), [2, 3, 1]);
  moveTab(1, -5);
  assert.deepEqual(ids(), [1, 2, 3]);
  moveTab(2, 99);
  assert.deepEqual(ids(), [1, 3, 2]);
  const before = tabs.get();
  moveTab(9, 0);
  moveTab(1, 0);
  assert.equal(tabs.get(), before); // nothing moved: no redraw
});

test("moveActiveTab steps and stops at the ends", () => {
  reset();
  activeTabId.set(2);
  moveActiveTab(-1);
  moveActiveTab(-1);
  assert.deepEqual(ids(), [2, 1, 3]);
  moveActiveTab(1);
  assert.deepEqual(ids(), [1, 2, 3]);
});

test("dropIndex does not swap back a narrow tab dragged past a wide one", () => {
  assert.equal(dropIndex([{ left: 50, width: 200 }], 149), 0);
  assert.equal(dropIndex([{ left: 50, width: 200 }], 151), 1);
  assert.equal(dropIndex([{ left: 0, width: 200 }], 151), 1); // the same pointer after the swap
});
