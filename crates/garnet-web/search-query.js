// Shared by repository and issue search. The native input stays authoritative for selection,
// clipboard, undo, URL serialization, and live filtering.
function searchQuery(field, repositoryWide) {
    const keys = ['status', 'tag', 'author', 'path', '-path', 'language'];
    if (repositoryWide) keys.unshift('type', 'in', 'id', 'change');
    const quote = (key, value) => key === 'in' ? `"${value.replace(/["\\]/g, '\\$&')}"` : /\s/.test(value) ? `"${value}"` : value;
    const tokenKeys = repositoryWide ? keys : ['type', 'id', 'change', ...keys];
    const tokenPattern = new RegExp(String.raw`(?:^|(?<=\s))(?:(?::|(?!in:))(${tokenKeys.join('|')}):(\s*)("(?:\\.|[^"\\])*(?:"|$)|[^\s]*)|"[^"]*(?:"|$)|\/(?:\\.|[^/\\])*\/(?=\s|$)|\S+)`, 'g');
    const tokens = () => [...field.value.matchAll(tokenPattern)];
    const box = document.createElement('div'); box.className = 'issue-query';
    const mirror = document.createElement('div'); mirror.className = 'issue-query-text';
    mirror.setAttribute('aria-hidden', 'true');
    const list = document.createElement('div'); list.className = 'issue-query-options';
    list.id = repositoryWide ? 'repo-query-options' : 'issue-query-options'; list.setAttribute('role', 'listbox'); list.setAttribute('aria-label', 'Search filter suggestions');
    field.before(box); box.append(mirror, field, list);
    field.setAttribute('role', 'combobox'); field.setAttribute('aria-controls', list.id);
    field.setAttribute('aria-autocomplete', 'list'); field.autocomplete = 'off'; field.spellcheck = false;
    let active = -1, choices = [], start = 0, end = 0;
    const markers = new Map();
    function paint() {
        markers.clear();
        const text = field.value; let pos = 0;
        mirror.replaceChildren();
        for (const match of tokens()) {
            if (!match[1] && !match[0].startsWith(':')) continue;
            mirror.append(text.slice(pos, match.index));
            if (!match[1]) {
                const partial = document.createElement('span'); partial.className = 'issue-query-key'; partial.textContent = match[0];
                markers.set(match.index, partial); mirror.append(partial); pos = match.index + match[0].length;
                continue;
            }
            const key = document.createElement('span'); key.className = 'issue-query-key'; key.textContent = (match[0].startsWith(':') ? ':' : '') + match[1] + ':';
            if (match[3]) key.dataset.end = match.index + match[0].length;
            markers.set(match.index, key);
            const value = document.createElement('span'); value.className = 'issue-query-value'; value.textContent = match[3];
            mirror.append(key, match[2], value); pos = match.index + match[0].length;
        }
        mirror.append(text.slice(pos)); mirror.scrollLeft = field.scrollLeft;
    }
    function close() {
        active = -1; list.hidden = true; field.setAttribute('aria-expanded', 'false'); field.removeAttribute('aria-activedescendant');
    }
    let completing = false, anchor = null;
    function positionList() {
        if (!list.hidden) {
            const left = anchor ? anchor.getBoundingClientRect().left - box.getBoundingClientRect().left : 0;
            list.style.left = Math.max(0, Math.min(left, box.clientWidth - list.offsetWidth)) + 'px';
        }
    }
    function suggest() {
        close();
        if (completing) return;
        if (document.activeElement !== field || field.selectionStart !== field.selectionEnd) return;
        const caret = field.selectionStart;
        const token = tokens().find(m => m.index <= caret && caret <= m.index + m[0].length);
        start = token?.index ?? caret; end = start + (token?.[0].length ?? 0);
        const prefix = field.value.slice(start, caret);
        if (!prefix.startsWith(':')) return;
        anchor = markers.get(start);
        if (!prefix.slice(1).includes(':')) {
            choices = keys.filter(k => k.startsWith(prefix.slice(1).toLowerCase())).map(k => ({label: `:${k}:`, insert: `:${k}: `}));
            // Editing the key of a complete expression must keep its value.
            if (token?.[1]) end = start + token[1].length + 2 + token[2].length;
        } else {
            const key = token?.[1];
            if (!keys.includes(key)) return;
            start += key.length + 2 + token[2].length;
            const typed = field.value.slice(start, caret).replace(/^"|"$/g, '').toLowerCase();
            const values = key === 'type' ? ['file', 'issue', 'commit'] : key === 'in' ? ['::@'] : key === 'status' ? ['open', 'closed'] : ['author', 'tag'].includes(key)
                ? [...document.querySelectorAll(`#issue-results [data-filter="${key}"]`)].map(a => a.dataset.value) : [];
            choices = values.filter(v => v.toLowerCase().includes(typed))
                .sort((a,b) => Number(b.toLowerCase().startsWith(typed)) - Number(a.toLowerCase().startsWith(typed)))
                .map(v => ({label: v, insert: quote(key, v) + (end === field.value.length ? ' ' : '')}));
        }
        if (!choices.length) return;
        list.replaceChildren(...choices.map(({label}, i) => {
            const option = document.createElement('div'); option.id = `${list.id}-${i}`;
            option.setAttribute('role', 'option'); option.setAttribute('aria-selected', 'false'); option.textContent = label;
            option.onmousedown = e => e.preventDefault(); option.onclick = () => choose(i); return option;
        }));
        list.hidden = false; positionList(); field.setAttribute('aria-expanded', 'true');
        if (repositoryWide) field.dispatchEvent(new Event('filters-open'));
    }
    function choose(i) {
        field.setRangeText(choices[i].insert, start, end, 'end');
        completing = !choices[i].insert.endsWith(': ');
        field.dispatchEvent(new Event('input', {bubbles:true}));
        completing = false;
    }
    field.addEventListener('input', () => { paint(); suggest(); });
    // Keep the input on top so users can still drag-select across a qualifier.
    function keyAt(event) {
        for (const [index, marker] of markers) {
            if (!marker.dataset.end) continue;
            const rect = marker.getBoundingClientRect();
            if (event.clientX >= rect.left && event.clientX < rect.right &&
                event.clientY >= rect.top && event.clientY <= rect.bottom) return [index, Number(marker.dataset.end)];
        }
    }
    field.addEventListener('pointermove', e => { field.style.cursor = keyAt(e) ? 'pointer' : ''; });
    field.addEventListener('click', e => {
        if (e.detail !== 1 || e.shiftKey || field.selectionStart !== field.selectionEnd) return;
        const range = keyAt(e);
        if (!range) return;
        let [from, to] = range;
        while (/\s/.test(field.value.charAt(to)) && to < field.value.length) to++;
        if (to === field.value.length) while (from && /\s/.test(field.value[from - 1])) from--;
        field.setRangeText('', from, to, 'start');
        field.style.cursor = '';
        completing = true;
        field.dispatchEvent(new Event('input', {bubbles:true}));
        completing = false;
    });
    field.addEventListener('pointerdown', close);
    field.addEventListener('blur', close); field.addEventListener('scroll', () => { mirror.scrollLeft = field.scrollLeft; positionList(); });
    new ResizeObserver(positionList).observe(box);
    field.addEventListener('keydown', e => { if (['ArrowLeft','ArrowRight','Home','End'].includes(e.key)) close(); });
    field.addEventListener('keydown', e => {
        if (e.isComposing || (repositoryWide && list.hidden && !document.querySelector('#suggestions').hidden)) return;
        if (e.key === 'Escape') { close(); return; }
        if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
            if (list.hidden) return;
            e.preventDefault();
            if (active >= 0) list.children[active].setAttribute('aria-selected','false');
            active = active < 0 ? (e.key === 'ArrowDown' ? 0 : choices.length - 1) : (active + (e.key === 'ArrowDown' ? 1 : -1) + choices.length) % choices.length;
            const option = list.children[active]; option.setAttribute('aria-selected','true');
            field.setAttribute('aria-activedescendant', option.id); option.scrollIntoView({block:'nearest'});
        } else if (e.key === 'Enter' && !list.hidden && active >= 0) { e.preventDefault(); choose(active); }
        else if (e.key === 'Enter') close();
    });
    paint(); close();
    return { query: () => field.value.trim(), suggesting: () => !list.hidden, set(key, value) {
        const matches = tokens().filter(m => m[1] === key);
        if (key === 'tag' && matches.some(m => m[3] === quote(key, value))) return;
        let text = field.value;
        if (key !== 'tag') for (const m of matches.reverse()) text = text.slice(0,m.index) + text.slice(m.index+m[0].length);
        field.value = [text.trim(), value && `:${key}: ${quote(key, value)}`].filter(Boolean).join(' ');
        paint(); close();
    }};
}
