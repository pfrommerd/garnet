import {highlight, normalizeLanguage, setConfig} from '@arborium/arborium';
const url = name => '/editor-asset?name=' + encodeURIComponent(name);
setConfig({
  resolveJs: ({language}) => import(url(language+'.js')),
  resolveWasm: ({language}) => fetch(url(language+'.wasm')),
  resolveHostJs: () => import(url('host.js')),
  resolveHostWasm: () => fetch(url('host.wasm')),
});

const encoder = new TextEncoder(), decoder = new TextDecoder();
let renderer;
async function loadMarkdown() {
  let draft, html, fences;
  const read = (ptr,len) => decoder.decode(new Uint8Array(instance.exports.memory.buffer,ptr,len));
  const {instance} = await WebAssembly.instantiateStreaming(fetch(url('preview.wasm')), {preview:{
    read_draft(ptr,len) { new Uint8Array(instance.exports.memory.buffer,ptr,len).set(draft); },
    emit_html(ptr,len) { html = read(ptr,len); },
    enqueue_fence(ip,il,tp,tl) { return fences.push([read(ip,il),read(tp,tl)])-1; },
  }});
  return async text => {
    draft = encoder.encode(text);
    if (draft.length > 256*1024) throw Error('Draft exceeds the preview size limit.');
    fences = []; instance.exports.render_draft(draft.length);
    // Capture the synchronous render before loading any fence grammars asynchronously.
    const body = html, blocks = fences;
    draft = html = fences = null;
    const rendered = await Promise.all(blocks.map(async ([info,source]) => {
      const lang = normalizeLanguage(info.trim().split(/[\s,]/)[0]);
      const escaped = () => source.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;');
      const code = lang ? await highlight(lang,source).catch(escaped) : escaped();
      return `<pre><code>${code.replace(/\n+$/, '')}${source.match(/\n*$/)[0]}</code></pre>`;
    }));
    return body.replace(/<!--garnet-fence:(\d+)-->/g, (_,i)=>rendered[i]);
  };
}
self.onmessage = async ({data:{id, kind, language, text}}) => {
  try {
    let html;
    if (kind === 'markdown') {
      renderer ??= loadMarkdown().catch(err => { renderer=null; throw err; });
      html = await (await renderer)(text);
    } else html = await highlight(language,text);
    self.postMessage({id, html});
  } catch (err) { self.postMessage({id, error:err.message || 'Could not render draft.'}); }
};
