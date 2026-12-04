import {highlight, normalizeLanguage, setConfig} from '@arborium/arborium';
const url = name => '/editor-asset?name=' + encodeURIComponent(name);
setConfig({
  resolveJs: ({language}) => import(url(language+'.js')),
  resolveWasm: ({language}) => fetch(url(language+'.wasm')),
  resolveHostJs: () => import(url('host.js')),
  resolveHostWasm: () => fetch(url('host.wasm')),
});

const encoder = new TextEncoder(), decoder = new TextDecoder();
const extensions = {
  rs:'rust', toml:'toml', md:'markdown', markdown:'markdown', mdown:'markdown', mkd:'markdown',
  html:'html', htm:'html', css:'css', js:'javascript', mjs:'javascript', cjs:'javascript', jsx:'javascript',
  ts:'typescript', tsx:'typescript', py:'python', yaml:'yaml', yml:'yaml', sql:'sql', sh:'bash', bash:'bash', json:'json',
};
const supported = new Set(Object.values(extensions));
function fileLanguage(path) {
  const name = path.split('/').pop().toLowerCase();
  if (name === 'cargo.lock') return 'toml';
  if (['.bashrc','.bash_profile','.profile'].includes(name)) return 'bash';
  const ext = name.match(/\.([^.]+)$/)?.[1];
  return Object.hasOwn(extensions,ext) ? extensions[ext] : null;
}
// Arborium emits escaped text and fixed <a-*> tags. Balance tags at line
// boundaries so each row is independently paintable, even inside a comment.
function splitLines(html) {
  const lines = [], open = [];
  let line = '', pos = 0;
  for (const match of html.matchAll(/<\/?(a-[a-z0-9]+)>|\n/g)) {
    line += html.slice(pos,match.index);
    pos = match.index + match[0].length;
    if (match[1]) {
      if (match[0][1] === '/') open.pop(); else open.push(match[1]);
      line += match[0];
    } else {
      lines.push(line + open.slice().reverse().map(t=>`</${t}>`).join(''));
      line = open.map(t=>`<${t}>`).join('');
    }
  }
  lines.push(line + html.slice(pos));
  return lines;
}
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
self.onmessage = async ({data:{id, kind, path, language, text}}) => {
  try {
    let html;
    if (kind === 'markdown') {
      renderer ??= loadMarkdown().catch(err => { renderer=null; throw err; });
      html = await (await renderer)(text);
    } else {
      const lang = path ? fileLanguage(path) : normalizeLanguage(language || '');
      if (supported.has(lang)) {
        html = await highlight(lang,text);
        if (kind === 'lines') { self.postMessage({id,lines:splitLines(html)}); return; }
        if (kind === 'fence') html = html.replace(/\n+$/,'') + text.match(/\n*$/)[0];
      }
    }
    self.postMessage({id, html});
  } catch (err) { self.postMessage({id, error:err.message || 'Could not render draft.'}); }
};
