import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {gunzipSync} from 'node:zlib';

// Exercise the shipped worker and WASM binary without a browser or npm dependencies.
test('after loading the renderer, changed drafts render without network access', async t => {
  const asset = async name => gunzipSync(await readFile(new URL(`./dist/${name}.gz`, import.meta.url)));
  let loads=0, result;
  t.mock.method(globalThis, 'fetch', async url => {
    assert.equal(url, '/editor-asset?name=preview.wasm');
    assert.equal(++loads, 1);
    return new Response(await asset('preview.wasm'), {headers:{'Content-Type':'application/wasm'}});
  });
  globalThis.self={postMessage: data => { result=data; }};
  t.after(()=>delete globalThis.self);
  await import('data:text/javascript;base64,'+(await asset('worker.js')).toString('base64'));
  const render = async text => {
    await self.onmessage({data:{id:1,kind:'markdown',text}});
    assert.equal(result.error, undefined);
    return result.html;
  };
  assert.match(await render('# First draft'), /<h1>First draft<\/h1>/);
  const html=await render('---\nlabels: [draft, 🦀]\n---\n# Changed\n\n- [x] done\n\n<img src=x>\n\n```\n<script>\n```\n');
  assert.match(html, /<li>🦀<\/li>/);
  assert.match(html, /<h1>Changed<\/h1>/);
  assert.match(html, /type="checkbox"/);
  assert.match(html, /<pre><code>&lt;script&gt;\n<\/code><\/pre>/);
  assert.doesNotMatch(html, /<img|<script/);
  assert.equal(loads,1);
});
