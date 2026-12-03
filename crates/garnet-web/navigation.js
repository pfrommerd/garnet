// The plain query is the URL/form contract. Enhance recognized qualifiers into
// removable buttons; quoted literals and /regexes/ remain ordinary search text.
const editors = new Map();
for (const field of document.querySelectorAll('input[name=q], #issue-tags')) {
    const tagsOnly = field.name === 'tags';
    const owner = field.form;
    const box = document.createElement('div'); box.className = 'query-editor';
    field.before(box); box.append(field);
    let pills = [];
    function add(key, value) {
        if (key !== 'tag') pills = pills.filter(([k]) => k !== key);
        if (value && !pills.some(([k,v]) => k === key && v === value)) pills.push([key,value]);
    }
    function draw() {
        box.querySelectorAll('button').forEach(b => b.remove());
        for (const [key,value] of pills) {
            const b = document.createElement('button'); b.type = 'button'; b.className = 'query-pill';
            const label = tagsOnly ? value : `${key}: ${value}`;
            b.textContent = `${label} ×`; b.setAttribute('aria-label', `Remove ${label}`);
            b.onclick = () => { pills = pills.filter(([k,v]) => k !== key || v !== value); draw(); field.focus(); field.dispatchEvent(new Event('input')); };
            field.before(b);
        }
    }
    function tokenize(final) {
        if (tagsOnly) {
            // Consume complete tags from the left; leave unfinished input editable.
            const token = /^\s*(?:"([^"]+)"|([^\s"]+))(?:\s+|$)/;
            let match;
            while ((match = token.exec(field.value)) && (final || /\s$/.test(match[0]))) {
                add('tag', match[1] ?? match[2]);
                field.value = field.value.slice(match[0].length);
            }
            draw();
            return;
        }
        const parts = /(?:^|\s+)(?:(type|status|author|tag|path|-path|language|id|change):\s*("(?:\\.|[^"\\])*"|[^\s"]+)|"(?:\\.|[^"\\])*"|\/(?:\\.|[^/\\])*\/(?=\s|$)|\S+)/g;
        field.value = field.value.replace(parts, (token,key,raw,at,source) => {
            if (!key || (!final && at+token.length===source.length)) return token;
            const value = raw.replace(/^"|"$/g,'');
            if (key==='type' && !['file','issue','commit'].includes(value) || key==='status' && !['open','closed'].includes(value)) return token;
            add(key,value); return '';
        }).trimStart(); draw();
    }
    const query = () => [...pills.map(([k,v]) => `${tagsOnly ? '' : k + ':'}${/\s/.test(v)?`"${v}"`:v}`),field.value].join(' ').trim();
    owner.addEventListener('formdata', e => e.formData.set(field.name,query()));
    field.addEventListener('input', () => {if (/\s$/.test(field.value)) tokenize(false);});
    field.addEventListener('keydown', e => {
        if (e.key !== 'Backspace' || e.isComposing || !pills.length ||
            field.selectionStart !== 0 || field.selectionEnd !== 0) return;
        e.preventDefault();
        pills.pop();
        draw();
        field.dispatchEvent(new Event('input', {bubbles: true}));
    });
    field.addEventListener('change', () => tokenize(true));
    editors.set(owner,{query,set(key,value){tokenize(true);add(key,value);draw();}}); tokenize(true);
}
const form = document.querySelector('.quick-search');
const input = form.elements.q;
const menu = document.querySelector('#suggestions');
const switchers = document.querySelectorAll('.switcher');
let timer, request;

function closeSearch() {
    clearTimeout(timer);
    request?.abort();
    menu.hidden = true;
}

function suggest() {
    closeSearch();
    if (!editors.get(form).query()) return;
    const params = new URLSearchParams(new FormData(form));
    const all = document.createElement('a');
    all.href = `/search?${params}`;
    all.textContent = 'View all search results →';
    const status = document.createElement('span');
    status.setAttribute('role', 'status');
    status.textContent = 'Searching…';
    menu.replaceChildren(status, all);
    menu.hidden = false;
    params.set('preview', '1');
    const controller = request = new AbortController();
    async function loadPreview() {
        try {
            const response = await fetch(`/search?${params}`, {signal: controller.signal});
            if (!response.ok) throw Error();
            const doc = new DOMParser().parseFromString(await response.text(), 'text/html');
            if (controller.signal.aborted) return;
            const preview = doc.querySelector('.preview-results');
            if (!preview) throw Error();
            menu.firstElementChild.replaceWith(preview);
            if (preview.querySelector('.indexing')) timer = setTimeout(loadPreview, 1500);
        } catch {
            if (!controller.signal.aborted) {
                status.textContent = 'Preview unavailable';
                menu.firstElementChild.replaceWith(status);
            }
        }
    }
    timer = setTimeout(loadPreview, 180);
}
input.addEventListener('input', suggest);
input.addEventListener('focus', suggest);
form.addEventListener('focusout', e => { if (!form.contains(e.relatedTarget)) closeSearch(); });
form.addEventListener('keydown', e => {
    if (e.key === 'Escape') { input.focus(); closeSearch(); return; }
    if (menu.hidden || !['ArrowDown', 'ArrowUp'].includes(e.key)) return;
    e.preventDefault();
    const items = [input, ...menu.querySelectorAll('a')];
    items[(items.indexOf(document.activeElement) + (e.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length].focus();
});
document.addEventListener('click', e => {
    for (const switcher of switchers) if (!switcher.contains(e.target)) switcher.open = false;
    if (!form.contains(e.target)) closeSearch();
});
for (const switcher of switchers) switcher.addEventListener('keydown', e => {
    if (e.key === 'Escape') { switcher.open = false; switcher.querySelector('summary').focus(); }
});

const issueFilter = document.querySelector('.issue-filter');
if (issueFilter) {
    const status = document.querySelector('#issue-search-status');
    let results = document.querySelector('#issue-results');
    let delay, active;
    function update(wait) {
        clearTimeout(delay);
        active?.abort();
        const controller = active = new AbortController();
        const params = new URLSearchParams(new FormData(issueFilter));
        const url = `${issueFilter.action}?${params}`;
        results.setAttribute('aria-busy', 'true');
        status.textContent = '';
        delay = setTimeout(async () => {
            try {
                const response = await fetch(`${url}&fragment=1`, {signal: controller.signal});
                if (!response.ok) throw Error();
                const doc = new DOMParser().parseFromString(await response.text(), 'text/html');
                const next = doc.querySelector('#issue-results');
                if (!next) throw Error();
                if (controller.signal.aborted) return;
                results.replaceWith(next);
                results = next;
                history.replaceState(null, '', url);
                status.textContent = '';
            } catch {
                if (controller.signal.aborted) return;
                results.removeAttribute('aria-busy');
                status.textContent = 'Could not update issues. Submit the filter to retry.';
            }
        }, wait);
    }
    document.addEventListener('keydown', e => {
        const menu = e.target.closest('.issue-filter-menus details[open]');
        if (menu && e.key === 'Escape') {
            menu.open = false;
            menu.querySelector('summary').focus();
        }
    });
    issueFilter.elements.q.addEventListener('input', () => update(180));
    issueFilter.addEventListener('submit', e => { e.preventDefault(); update(0); });
    document.addEventListener('submit', e => {
        if (!e.target.matches('.issue-states form[data-status]')) return;
        e.preventDefault();
        editors.get(issueFilter).set('status', e.target.dataset.status);
        issueFilter.elements.q.focus();
        update(0);
    });
    document.addEventListener('click', e => {
        const open = results.querySelector('.issue-filter-menus details[open]');
        if (open && !open.contains(e.target)) open.open = false;
        const tab = e.target.closest('.issue-states a');
        if (!tab || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
        e.preventDefault();
        editors.get(issueFilter).set(tab.dataset.filter, tab.dataset.value);
        if (open) open.open = false;
        issueFilter.elements.q.focus();
        update(0);
    });
}
