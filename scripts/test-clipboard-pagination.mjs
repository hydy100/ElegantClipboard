// Run the actual Zustand store and classifiers; mock only the native transport.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import ts from 'typescript';
import { create } from 'zustand';

function load(file, modules = {}, globals = {}) {
  const context = { exports: {}, Set, Map, Promise, console, ...globals, require: name => {
    assert(name in modules, `Unmocked import ${name}`);
    return modules[name];
  } };
  vm.runInNewContext(ts.transpileModule(fs.readFileSync(file, 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText, context);
  return context.exports;
}
const format = load('src/lib/format.ts');
const constants = load('src/lib/constants.ts');
const makeItems = count => Array.from({ length: count }, (_, i) => ({
  id: count - i, content_type: 'text', text_content: null, preview: `plain item ${i}`,
  is_pinned: i < 3, is_favorite: i % 2 === 0, content_hash: `hash-${i}`,
}));
function fixture(data = makeItems(501)) {
  const requests = [], listeners = new Map();
  let fail = false, intercept;
  const settings = { hideFavoritedFromMain: false, hideTaggedFromMain: false };
  const native = async (command, args) => {
    requests.push({ command, ...args });
    if (intercept) return intercept(command, args);
    if (fail) throw new Error('injected IPC failure');
    if (command === 'get_clipboard_items') {
      const rows = data.filter(item => (!args.favoriteOnly || item.is_favorite) &&
        (!args.search || item.preview.includes(args.search)) &&
        (!args.contentType || args.contentType.split(',').includes(item.content_type)));
      return rows.slice(args.offset, args.offset + args.limit);
    }
    if (command === 'delete_clipboard_item') data.splice(data.findIndex(i => i.id === args.id), 1);
    return null;
  };
  const exports = load('src/stores/clipboard.ts', {
    zustand: { create }, '@tauri-apps/api/core': { invoke: native },
    '@tauri-apps/api/event': { listen: async (name, cb) => { listeners.set(name, cb); return () => listeners.delete(name); } },
    '@/hooks/useInputFocus': { cancelPendingFocusRestore() {} },
    '@/lib/constants': constants, '@/lib/format': format, '@/lib/logger': { logError() {} },
    '@/stores/ui-settings': { useUISettings: { getState: () => settings } },
  });
  return { store: exports.useClipboardStore, exports, requests, listeners, settings, setFail: value => { fail = value; }, setIntercept: value => { intercept = value; } };
}
const tests = [];
tests.push(['search reaches unseen history while a previous page is still loading', async () => {
  const data = makeItems(501);
  data[500].preview = '末页唯一关键词';
  const f = fixture(data);
  await f.store.getState().fetchItems();
  assert.equal(f.store.getState().items.length, 200);
  let finish;
  f.setIntercept(() => new Promise(resolve => { finish = resolve; }));
  const pending = f.store.getState().loadMore();
  f.setIntercept(null);
  f.store.getState().setSearchQuery('唯一关键词');
  await f.store.getState().fetchItems();
  assert.equal(f.requests.at(-1).offset, 0);
  assert.equal(f.requests.at(-1).search, '唯一关键词');
  assert.equal(f.store.getState().items[0].id, data[500].id);
  finish(data.slice(200, 400));
  await pending;
  assert.equal(f.store.getState().items.length, 1);
  assert.equal(f.store.getState().items[0].id, data[500].id);
}]);
tests.push(['matching rows paginate independently from the history view', async () => {
  const data = makeItems(650);
  for (const item of data.slice(220)) item.preview = '匹配';
  const { store, requests } = fixture(data);
  await store.getState().fetchItems();
  store.getState().setSearchQuery('匹配');
  await store.getState().fetchItems();
  assert.equal(store.getState().items.length, 200);
  await Promise.all([store.getState().loadMore(), store.getState().loadMore()]);
  await store.getState().loadMore();
  assert.deepEqual(requests.slice(1).map(r => r.offset), [0, 200, 400]);
  assert.equal(store.getState().items.length, 430);
  assert.equal(store.getState().hasMore, false);
}]);
tests.push(['bounded first page, ordered append, no duplicate end requests', async () => {
  const { store, requests } = fixture();
  await store.getState().fetchItems();
  assert.equal(store.getState().items.length, 200);
  assert.equal(requests[0].limit, 200);
  await Promise.all([store.getState().loadMore(), store.getState().loadMore()]);
  assert.equal(store.getState().items.length, 400);
  assert.equal(requests.length, 2);
  await store.getState().loadMore();
  assert.equal(store.getState().items.length, 501);
  assert.equal(new Set(store.getState().items.map(i => i.id)).size, 501);
  assert.equal(store.getState().hasMore, false);
}]);
tests.push(['sparse logical code filter scans past empty raw pages', async () => {
  const data = makeItems(405);
  data[401].preview = 'function example() {\n  return true;\n}';
  assert.equal(format.getLogicalContentType(data[401]), 'code');
  const { store, requests } = fixture(data);
  store.setState({ selectedCategory: 'code' });
  await store.getState().fetchItems();
  assert.equal(store.getState().items.length, 1);
  assert.equal(store.getState().items[0].id, data[401].id);
  assert.equal(requests.length, 3);
  assert.equal(store.getState().hasMore, false);
}]);
tests.push(['search change rejects late page and stops old sparse scans', async () => {
  const f = fixture();
  await f.store.getState().fetchItems();
  let finish;
  f.setIntercept(() => new Promise(resolve => { finish = resolve; }));
  const pending = f.store.getState().loadMore();
  f.store.getState().setSearchQuery('new query');
  finish(makeItems(200)); await pending;
  assert.equal(f.store.getState().items.length, 200);
  assert.equal(f.store.getState().isLoadingMore, false);
  assert.equal(f.store.getState().hasMore, false);
}]);
tests.push(['failed next page is retryable without changing offset', async () => {
  const f = fixture(); await f.store.getState().fetchItems();
  f.setFail(true); await f.store.getState().loadMore();
  assert.equal(f.store.getState()._nextOffset, 200);
  assert.equal(f.store.getState().hasMore, true);
  f.setFail(false); await f.store.getState().loadMore();
  assert.equal(f.store.getState().items.length, 400);
}]);
tests.push(['failed initial query retries from zero, never appends stale view', async () => {
  const f = fixture(); await f.store.getState().fetchItems();
  f.setFail(true); await f.store.getState().fetchItems();
  assert.equal(f.store.getState()._nextOffset, 0);
  f.setFail(false); await f.store.getState().loadMore();
  assert.equal(f.store.getState().items.length, 200);
}]);
tests.push(['delete rebuilds loaded prefix so following offset cannot skip a row', async () => {
  const f = fixture(); await f.store.getState().fetchItems();
  await f.store.getState().deleteItem(f.store.getState().items[0].id);
  await f.store.getState().loadMore();
  assert.equal(f.store.getState().items.length, 400);
  assert.equal(f.store.getState().items[399].id, 101);
}]);
tests.push(['native updates invalidate in-flight pages and preserve a loaded prefix', async () => {
  const f = fixture(); await f.store.getState().fetchItems(); await f.store.getState().loadMore();
  await f.store.getState().setupListener();
  await f.listeners.get('clipboard-updated')({ payload: 10000 });
  assert.equal(f.store.getState().items.length, 400);
  assert.equal(f.store.getState()._nextOffset, 400);
  assert(f.requests.every(r => r.command === 'get_clipboard_items'));
}]);
tests.push(['explicit select-all includes unloaded rows, favorites and tag filters forwarded', async () => {
  const f = fixture(); await f.store.getState().fetchItems(); await f.store.getState().selectAll();
  assert.equal(f.store.getState().selectedIds.size, 501);
  assert.equal(f.store.getState().hasMore, false);
  f.store.setState({ selectedCategory: '__favorites__', selectedTagId: 7 });
  await f.store.getState().fetchItems();
  assert.equal(f.requests.at(-1).tagId, 7);
  assert.equal(f.requests.at(-1).favoriteOnly, true);
}]);
tests.push(['select-all failure never selects only the loaded page', async () => {
  const f = fixture(); await f.store.getState().fetchItems(); f.setFail(true);
  await f.store.getState().selectAll();
  assert.equal(f.store.getState().selectedIds.size, 0);
}]);
tests.push(['deselect and leaving batch mode cancel late select-all authorization', async () => {
  for (const cancel of [state => state.deselectAll(), state => state.setBatchMode(false)]) {
    const f = fixture(); await f.store.getState().fetchItems();
    let finish; f.setIntercept(() => new Promise(resolve => { finish = resolve; }));
    const pending = f.store.getState().selectAll();
    cancel(f.store.getState()); finish(makeItems(501)); await pending;
    assert.equal(f.store.getState().selectedIds.size, 0);
  }
}]);
tests.push(['tag-driven removals invalidate the native page offset', async () => {
  const f = fixture(); await f.store.getState().fetchItems();
  const before = f.store.getState()._fetchId;
  f.exports.removeVisibleClipboardItem(f.store.getState().items[0].id);
  assert(f.store.getState()._fetchId > before);
  for (let i = 0; i < 12; i++) await Promise.resolve();
  assert.equal(f.store.getState()._nextOffset, 200);
}]);
tests.push(['actual keyboard hook loads the next page and advances only in the same view', async () => {
  const f = fixture(); await f.store.getState().fetchItems(); f.store.getState().setActiveIndex(199);
  const effects = [], handlers = new Map(), scrolls = [];
  const select = selector => selector(f.store.getState()); select.getState = f.store.getState;
  class Element {}
  const hooks = load('src/hooks/useClipboardKeyNav.ts', {
    react: { useCallback: fn => fn, useRef: current => ({ current }), useEffect: fn => effects.push(fn) },
    '@tauri-apps/api/event': { listen: async () => () => {} },
    '@/hooks/useInputFocus': { focusWindowImmediately: async () => {} },
    '@/lib/constants': constants, '@/lib/logger': { logError() {} },
    '@/stores/clipboard': { useClipboardStore: select },
    '@/stores/ui-settings': { useUISettings: { getState: () => ({ keyboardNavigation: true }) } },
  }, { document: { activeElement: null, addEventListener: (name, fn) => handlers.set(name, fn), removeEventListener() {} },
    HTMLElement: Element, HTMLInputElement: class extends Element {}, HTMLTextAreaElement: class extends Element {} });
  hooks.useClipboardKeyNav({ searchInputRef: { current: null }, virtuosoRef: { current: { scrollToIndex: value => scrolls.push(value.index) } } });
  const cleanups = effects.map(fn => fn());
  handlers.get('keydown')({ key: 'ArrowDown', target: null, preventDefault() {} });
  for (let i = 0; i < 12; i++) await Promise.resolve();
  assert.equal(f.store.getState().activeIndex, 200);
  assert.equal(scrolls.at(-1), 200);
  f.store.getState().setActiveIndex(399);
  let finish; f.setIntercept(() => new Promise(resolve => { finish = resolve; }));
  handlers.get('keydown')({ key: 'ArrowDown', target: null, preventDefault() {} });
  f.store.getState().setSearchQuery('changed'); finish(makeItems(101));
  for (let i = 0; i < 12; i++) await Promise.resolve();
  assert.equal(f.store.getState().activeIndex, 399);
  cleanups.forEach(fn => fn?.());
}]);
for (const [name, test] of tests) { await test(); console.log(`PASS ${name}`); }
console.log(`RESULT ${tests.length}/${tests.length} pagination cases passed`);
