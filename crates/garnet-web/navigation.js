const divider = document.querySelector('.tree-divider');
const treeWidthKey = 'garnet.fileViewer.width';
if (divider) {
    const pane = divider.parentElement;
    const grid = pane.parentElement;
    const min = 160;
    function restoreTreeWidth() {
        try {
            const width = Number(localStorage.getItem(treeWidthKey));
            if (Number.isFinite(width) && width >= min) grid.style.setProperty('--tree-track', `min(${width - 12}px, 50%)`);
        } catch { /* Resizing still works without storage. */ }
    }
    restoreTreeWidth();
    window.addEventListener('pageshow', event => { if (event.persisted) restoreTreeWidth(); });
    const max = () => Math.floor(grid.clientWidth / 2);
    function setWidth(px) {
        // The pane also covers the grid's left outer padding.
        const width = Math.max(min, Math.min(max(), px));
        grid.style.setProperty('--tree-track', `min(${width - 12}px, 50%)`);
    }
    function rememberWidth() {
        if (!grid.style.getPropertyValue('--tree-track')) return;
        try { localStorage.setItem(treeWidthKey, String(pane.offsetWidth)); } catch { /* Storage unavailable. */ }
    }
    divider.addEventListener('lostpointercapture', rememberWidth);
    const syncRange = () => {
        divider.setAttribute('aria-valuemin', min);
        divider.setAttribute('aria-valuemax', max());
        divider.setAttribute('aria-valuenow', pane.offsetWidth);
        divider.setAttribute('aria-valuetext', `${pane.offsetWidth} pixels`);
    };
    new ResizeObserver(syncRange).observe(grid);
    new ResizeObserver(syncRange).observe(pane);
    let offset = 0;
    divider.addEventListener('pointerdown', event => {
        if (!event.isPrimary || event.button !== 0) return;
        offset = pane.offsetWidth - event.clientX;
        divider.setPointerCapture(event.pointerId);
    });
    divider.addEventListener('pointermove', event => {
        if (divider.hasPointerCapture(event.pointerId)) setWidth(event.clientX + offset);
    });
    divider.addEventListener('keydown', event => {
        const width = {ArrowLeft: pane.offsetWidth - 16, ArrowRight: pane.offsetWidth + 16, Home: min, End: max()}[event.key];
        if (width === undefined) return;
        event.preventDefault();
        setWidth(width);
        rememberWidth();
    });
}
document.querySelector('.file-tree')?.addEventListener('click', async event => {
    const toggle = event.target.closest('button[data-branch]');
    if (!toggle || toggle.disabled) return;
    const row = toggle.closest('.tree-row');
    let children = row.nextElementSibling;
    if (!children) {
        toggle.disabled = true;
        try {
            const response = await fetch(toggle.dataset.branch);
            if (!response.ok) throw Error();
            const doc = new DOMParser().parseFromString(await response.text(), 'text/html');
            children = doc.querySelector('ul.tree-branch');
            if (!children) throw Error();
            row.after(children);
        } catch {
            // The regular directory page also provides the listing.
            location.assign(row.querySelector('a').href);
            return;
        } finally { toggle.disabled = false; }
    }
    const open = toggle.getAttribute('aria-expanded') !== 'true';
    children.hidden = !open;
    toggle.setAttribute('aria-expanded', String(open));
});

const editors = new Map();
for (const field of document.querySelectorAll('input[type=search][name=q], #issue-tags')) {
    const tagsOnly = field.name === 'tags';
    const owner = field.form;
    if (!tagsOnly) { editors.set(owner, searchQuery(field, owner.matches('.quick-search'))); continue; }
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
        // Consume complete tags from the left; leave unfinished input editable.
        const token = /^\s*(?:"([^"]+)"|([^\s"]+))(?:\s+|$)/;
        let match;
        while ((match = token.exec(field.value)) && (final || /\s$/.test(match[0]))) {
            add('tag', match[1] ?? match[2]);
            field.value = field.value.slice(match[0].length);
        }
        draw();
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
    if (!editors.get(form).query() || editors.get(form).suggesting()) return;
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
input.addEventListener('filters-open', closeSearch);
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
    if (!form.contains(e.target)) closeSearch();
});
for (const switcher of switchers) switcher.addEventListener('keydown', e => {
    if (e.key === 'Escape') {
        const panel = e.target.closest('.selector-action[open]') ?? switcher;
        panel.open = false;
        panel.querySelector('summary').focus();
    }
});
document.addEventListener('click', e => {
    const label = e.target.closest('.create-label');
    if (label) label.parentElement.querySelector('summary').click();
});
function bindSelector(panel) {
    const form = panel.querySelector('form');
    const field = form.elements.namedItem('name');
    let submitting = false;
    const error = form.querySelector('[role=alert]');
    function clearError() { field.removeAttribute('aria-invalid'); error.textContent = ''; }
    const entry = field.closest('.selector-entry');
    function syncIcon() { entry.classList.toggle('has-name', Boolean(field.value.trim())); }
    field.addEventListener('input', () => { syncIcon(); clearError(); });
    panel.addEventListener('toggle', () => {
        if (panel.open) { syncIcon(); field.focus(); }
        else { form.reset(); syncIcon(); clearError(); }
    });
    form.addEventListener('submit', async e => {
        e.preventDefault();
        if (submitting) return;
        if (!field.value.trim()) { field.focus(); return; }
        submitting = true;
        error.textContent = '';
        try {
            const response = await fetch('/selector', {method: 'POST', body: new URLSearchParams(new FormData(form))});
            if (!response.ok || !response.redirected) throw Error(await response.text() || 'Could not create selection');
            location.assign(response.url);
        } catch (cause) {
            field.setAttribute('aria-invalid', 'true');
            error.textContent = cause.message.replace(/^bad request:\s*/i, '');
            field.focus();
            submitting = false;
        }
    });
}

document.querySelectorAll('.selector-action').forEach(bindSelector);
for (const switcher of switchers) {
    const pane = switcher.querySelector('.revision-pane'), body = pane.querySelector('.revision-body');
    const cache = new Map();
    if (body.firstElementChild) cache.set(body.dataset.current, body.firstElementChild);
    const wsFilter = switcher.querySelector('.workspace-options .picker-filter');
    const revFilter = pane.querySelector('.picker-filter');
    function filterRows(rows, text, active) {
        const needle = text.trim().toLowerCase();
        let count = 0, lastMatch;
        for (const row of rows) {
            if (row.matches('.current-workspace, .working-copy, .viewing-commit')) { row.hidden = false; count++; continue; }
            const label = row.matches('a') ? row : row.querySelector('a');
            const matches = label.textContent.toLowerCase().includes(needle);
            row.hidden = !matches || ++count > 9;
            if (row.hidden && matches && label === active && lastMatch) { lastMatch.hidden = true; row.hidden = false; }
            if (!row.hidden) lastMatch = row;
        }
    }
    // Rows survive filtering: their DOM identity distinguishes bookmarks even at the same commit.
    const activeRows = new Map();
    let rowId = 0;
    const rowsFor = filter => filter === wsFilter
        ? [...switcher.querySelectorAll('.workspace-option:not([hidden]) > a:first-child, .workspace-options > .create-option summary')]
        : [...body.querySelectorAll('.revision-options a:not([hidden])')];
    function selectRow(filter, row) {
        activeRows.get(filter)?.classList.remove('picker-active');
        if (!row) { activeRows.delete(filter); filter.removeAttribute('aria-describedby'); return; }
        activeRows.set(filter, row); row.classList.add('picker-active');
        row.id ||= `picker-row-${++rowId}`;
        filter.setAttribute('aria-describedby', row.id);
    }
    function refilter(filter, rows) {
        const active = activeRows.get(filter);
        const index = active ? rowsFor(filter).indexOf(active) : -1;
        filterRows(rows, filter.value, active);
        if (active) {
            const visible = rowsFor(filter);
            // Don't turn Enter into a create action when a search has no matches.
            const results = visible.filter(el => el.matches('a'));
            selectRow(filter, visible.includes(active) ? active : results[Math.min(Math.max(index, 0), results.length - 1)]);
            activeRows.get(filter)?.scrollIntoView({block:'nearest'});
        }
    }
    function filterWorkspaces() { refilter(wsFilter, switcher.querySelectorAll('.workspace-option')); }
    function filterRevisions() { refilter(revFilter, body.querySelectorAll('.revision-options a')); }
    function enterRevisions() {
        const preferred = body.querySelector('.picker-results a[aria-current=true]') ?? body.querySelector('.viewing-commit, .working-copy[aria-current=true]') ?? body.querySelector('.working-copy') ?? rowsFor(revFilter)[0];
        if (preferred?.hidden) {
            // Make room for the selected bookmark even if it sorts below the nine-row limit.
            const visible = rowsFor(revFilter); visible.at(-1).hidden = true; preferred.hidden = false;
        }
        selectRow(revFilter, preferred);
        (preferred ?? revFilter).focus();
    }
    filterWorkspaces();
    function openWorkspaceSelector() {
        hide();
        switcher.open = true;
        wsFilter.focus();
    }
    document.addEventListener('click', e => {
        if (e.target.closest('[aria-controls="workspace-selector"]')) openWorkspaceSelector();
        else if (!switcher.contains(e.target)) switcher.open = false;
    });
    document.addEventListener('keydown', e => {
        if (!['/', '?'].includes(e.key) || e.defaultPrevented || e.repeat || e.isComposing || e.ctrlKey || e.metaKey || e.altKey ||
            e.target.isContentEditable || e.target.closest('input, textarea, select, [role="textbox"]')) return;
        if (e.key === '?') {
            if (input.disabled) return;
            e.preventDefault();
            switcher.open = false;
            input.focus();
            return;
        }
        e.preventDefault();
        openWorkspaceSelector();
    });
    wsFilter.addEventListener('input', () => { hide(); filterWorkspaces(); });
    revFilter.addEventListener('input', filterRevisions);
    let current, request, focusPane;
    function alignPane() {
        if (!current || pane.hidden) return;
        // Align the first result (normally Working copy), not the filter above it.
        const filterOffset = body.getBoundingClientRect().top - pane.getBoundingClientRect().top;
        const top = Math.max(0, Math.min(current.getBoundingClientRect().top - filterOffset, document.documentElement.clientHeight - pane.offsetHeight));
        pane.style.setProperty('--revision-top', `${top - switcher.getBoundingClientRect().top}px`);
    }
    new ResizeObserver(alignPane).observe(pane);
    window.addEventListener('resize', alignPane);
    window.addEventListener('scroll', alignPane, true);
    function hide(restore = false) {
        request?.abort(); pane.hidden = true; selectRow(revFilter, null);
        if (current) {
            const trigger = current.querySelector('.expand-revisions');
            trigger.setAttribute('aria-expanded', 'false');
            if (restore) { const link = current.querySelector('a'); selectRow(wsFilter, link); link.focus(); }
        }
        current = null;
    }
    async function show(row, focus) {
        if (current === row && !pane.hidden) {
            if (focus) {
                focusPane = true;
                if (!body.inert) { revFilter.value = ''; filterRevisions(); enterRevisions(); }
            }
            return;
        }
        request?.abort();
        current?.querySelector('.expand-revisions').setAttribute('aria-expanded', 'false');
        current = row; focusPane = focus;
        const key = row.dataset.key, trigger = row.querySelector('.expand-revisions');
        const controller = request = new AbortController();
        let content = cache.get(key);
        if (!content) {
            // Swap in the next workspace's rows in one paint, without flashing a placeholder.
            body.inert = true; body.setAttribute('aria-busy', 'true');
            try {
                const response = await fetch(trigger.href, {signal:controller.signal});
                if (!response.ok) throw Error();
                content = new DOMParser().parseFromString(await response.text(),'text/html').querySelector('.revision-options');
                if (!content) throw Error();
                if (controller.signal.aborted) return;
                cache.set(key,content);
            } catch {
                if (!controller.signal.aborted) {
                    body.inert = false; body.removeAttribute('aria-busy');
                    body.textContent = 'Could not load revisions.'; pane.hidden = false; alignPane();
                    trigger.setAttribute('aria-expanded','true');
                }
                return;
            }
        }
        if (!content.querySelector('a')) { hide(); return; }
        selectRow(revFilter, null);
        revFilter.value = ''; body.inert = false; body.removeAttribute('aria-busy');
        body.replaceChildren(content); filterRevisions(); pane.hidden = false; alignPane();
        trigger.setAttribute('aria-expanded','true');
        if (focusPane) enterRevisions();
    }
    switcher.querySelectorAll('.workspace-option').forEach(row => {
        row.addEventListener('pointerenter', e => { if (e.pointerType === 'mouse') show(row,false); });
        row.querySelector('.expand-revisions').addEventListener('click', e => { e.preventDefault(); show(row,true); });
        row.addEventListener('keydown', e => { if (e.key === 'ArrowRight' && !e.target.matches('input')) { e.preventDefault(); show(row,true); } });
    });
    pane.querySelector('.revision-back').addEventListener('click', () => hide(true));
    switcher.addEventListener('keydown', e => {
        if (e.defaultPrevented || e.altKey || e.ctrlKey || e.metaKey || e.isComposing) return;
        if (e.target.closest('.selector-action[open]')) return;
        if (switcher.open && e.target.closest('.switch-options') && !e.target.matches('input, textarea') &&
            (Array.from(e.key).length === 1 || e.key === 'Backspace') && !(e.key === ' ' && e.target.matches('summary, button'))) {
            const filter = pane.contains(e.target) ? revFilter : wsFilter;
            e.preventDefault();
            const row = e.target.closest('.workspace-option')?.querySelector('a') ?? e.target;
            if (rowsFor(filter).includes(row)) selectRow(filter, row);
            let {selectionStart, selectionEnd} = filter;
            filter.focus();
            if (e.key === 'Backspace' && selectionStart === selectionEnd) selectionStart -= [...filter.value.slice(0, selectionStart)].at(-1)?.length ?? 0;
            filter.setRangeText(e.key === 'Backspace' ? '' : e.key, selectionStart, selectionEnd, 'end');
            filter.dispatchEvent(new Event('input', {bubbles: true}));
            return;
        }
        if (e.shiftKey) return;
        if (e.target === wsFilter || e.target === revFilter) {
            const active = activeRows.get(e.target);
            if (active && e.key === 'Enter') { e.preventDefault(); active.click(); return; }
            if (e.key === 'ArrowRight' && e.target === wsFilter && active?.closest('.workspace-option') && wsFilter.selectionStart === wsFilter.value.length) {
                e.preventDefault(); show(active.closest('.workspace-option'), true); return;
            }
        }
        if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
            e.preventDefault();
            if (!switcher.open) { switcher.open = true; return; }
            const filter = pane.contains(e.target) ? revFilter : wsFilter;
            const items = rowsFor(filter);
            if (!items.length) return;
            const row = e.target === filter ? activeRows.get(filter) : e.target.closest('.workspace-option')?.querySelector('a') ?? e.target;
            const i = items.indexOf(row);
            const next = items[i < 0 ? (e.key === 'ArrowDown' ? 0 : items.length - 1) : (i + (e.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length];
            if (filter === wsFilter) hide();
            selectRow(filter, next); next.focus();
            return;
        }
        if (!pane.hidden && (e.key === 'Escape' || (e.key === 'ArrowLeft' && (!e.target.matches('input') || (e.target === revFilter && !revFilter.value))))) {
            e.preventDefault(); e.stopImmediatePropagation(); hide(true);
        }
    }, true);
    switcher.querySelector('.switch-options > .create-option')?.addEventListener('pointerenter', () => hide());
    switcher.addEventListener('toggle', () => {
        if (switcher.open) { wsFilter.focus(); return; }
        hide(); selectRow(wsFilter, null); wsFilter.value = ''; filterWorkspaces();
        for (const key of cache.keys()) if (key !== body.dataset.current) cache.delete(key);
    });
}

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
        const tab = e.target.closest('.issue-states a');
        if (!tab || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
        e.preventDefault();
        editors.get(issueFilter).set(tab.dataset.filter, tab.dataset.value);
        tab.closest('[popover]')?.hidePopover();
        issueFilter.elements.q.focus();
        update(0);
    });
}
