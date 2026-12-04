import {EditorView, Decoration, GutterMarker, gutter, keymap} from '@codemirror/view';
import {StateField, StateEffect} from '@codemirror/state';
import {defaultKeymap, history, historyKeymap} from '@codemirror/commands';

// Use document line parity: CodeMirror only mounts the visible gutter rows.
class LineNumber extends GutterMarker {
    constructor(number) {
        super();
        this.number = number;
        this.elementClass = number % 2 ? 'line-number' : 'line-number even';
    }
    eq(other) { return this.number === other.number; }
    toDOM() { return document.createTextNode(String(this.number)); }
}
const numbers = gutter({
    class: 'file-line-numbers',
    lineMarker: (view, line) => new LineNumber(view.state.doc.lineAt(line.from).number),
});

const paint = StateEffect.define();
const tokens = StateField.define({
    create: () => Decoration.none,
    update(value, tr) {
        return tr.effects.find(effect => effect.is(paint))?.value ?? value.map(tr.changes);
    },
    provide: field => EditorView.decorations.from(field),
});

function decorations(html) {
    // Measure JS string lengths (UTF-16), the coordinate system CodeMirror uses.
    // Only copy Arborium tag names; never mount the parsed HTML in the editor.
    const template = document.createElement('template');
    template.innerHTML = html;
    const walker = document.createTreeWalker(template.content, NodeFilter.SHOW_TEXT);
    const ranges = [];
    let pos = 0;
    while (walker.nextNode()) {
        const node = walker.currentNode, end = pos + node.length;
        const tag = node.parentElement?.localName;
        if (end > pos && /^a-[a-z0-9]+$/.test(tag)) {
            ranges.push(Decoration.mark({tagName:tag}).range(pos,end));
        }
        pos = end;
    }
    return Decoration.set(ranges);
}

export function mount(form, renderLocal) {
    const field = form.elements.markdown, filename = form.elements.filename;
    const host = document.createElement('div');
    field.before(host);
    const root = host.attachShadow({mode:'open'});
    const css = document.createElement('link');
    css.rel = 'stylesheet'; css.href = '/styles.css'; root.append(css);
    let version = 0, timer;
    function schedule() {
        const current = ++version;
        clearTimeout(timer);
        const path = filename?.value ?? form.elements.path.value;
        timer = setTimeout(async () => {
            let marks = Decoration.none;
            try {
                if (path) {
                    const html = await renderLocal({kind:'source',path,text:field.value});
                    if (current !== version) return;
                    if (html) marks = decorations(html);
                }
            } catch { /* Plain text remains editable if a grammar is unavailable. */ }
            if (current === version) view.dispatch({effects:paint.of(marks)});
        },100);
    }
    const view = new EditorView({
        doc:field.value, parent:root, root,
        extensions:[
            numbers, tokens, history(), keymap.of([...defaultKeymap,...historyKeymap]),
            EditorView.contentAttributes.of({'aria-label':'File contents',spellcheck:'false'}),
            EditorView.updateListener.of(update => {
                if (!update.docChanged) return;
                field.value = update.state.doc.toString();
                field.dispatchEvent(new Event('input'));
                schedule();
            }),
        ],
    });
    field.hidden = true;
    filename?.addEventListener('input',schedule);
    schedule();
}
