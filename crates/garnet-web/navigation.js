for (const snippet of document.querySelectorAll('[data-search-runs]:not([data-search-runs=""])')) {
    const text = snippet.textContent, parts = document.createDocumentFragment();
    let offset = 0;
    for (const run of snippet.dataset.searchRuns.split(',')) {
        const [skip,take] = run.split(':').map(Number);
        parts.append(text.slice(offset,offset+skip)); offset += skip;
        const mark = document.createElement('mark'); mark.textContent = text.slice(offset,offset+take);
        parts.append(mark); offset += take;
    }
    parts.append(text.slice(offset)); snippet.replaceChildren(parts);
}

const divider = document.querySelector('.tree-divider');
const treeWidthKey = 'garnet.fileViewer.width';
if (divider) {
    const pane = divider.parentElement;
    const grid = pane.parentElement;
    const min = 160;
    const max = () => Math.floor(grid.clientWidth / 2);
    function setWidth(px) {
        // The pane also covers the grid's left outer padding.
        const width = Math.max(min, Math.min(max(), px));
        document.documentElement.style.setProperty('--file-tree-track', `min(${width - 12}px, 50%)`);
    }
    function rememberWidth() {
        if (!document.documentElement.style.getPropertyValue('--file-tree-track')) return;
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
    if (e.isComposing) return;
    if (e.key === 'Enter' && e.target === input && !input.value.trim()) {
        e.preventDefault();
        e.target.blur(); // Leaving the form also dismisses suggestions via focusout.
        return;
    }
    if (menu.hidden || !['ArrowDown', 'ArrowUp'].includes(e.key)) return;
    e.preventDefault();
    const items = [input, ...menu.querySelectorAll('a')];
    items[(items.indexOf(document.activeElement) + (e.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length].focus();
});
document.addEventListener('click', e => {
    if (!form.contains(e.target)) closeSearch();
});
document.addEventListener('keydown', e => {
    if (e.key !== 'Escape' || e.isComposing || e.defaultPrevented) return;
    const focused = document.activeElement;
    if (!focused || focused === document.body) return;
    e.preventDefault();
    const picker = focused.closest('.switcher');
    if (picker) {
        for (const panel of picker.querySelectorAll('.selector-action[open]')) panel.open = false;
        picker.open = false;
    }
    focused.closest('[popover]:popover-open')?.hidePopover();
    // Closing a popover can restore focus to its trigger.
    document.activeElement?.blur();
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
    if (body.firstElementChild) cache.set(body.dataset.current, body.firstElementChild.cloneNode(true));
    const wsFilter = switcher.querySelector('.workspace-options .picker-filter');
    const revFilter = pane.querySelector('.picker-filter');
    const workspaceList = switcher.querySelector('.workspace-options .picker-results');
    const initialWorkspaces = workspaceList.cloneNode(true);
    const loads = new Map();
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
    function cancelLoad(filter) {
        loads.get(filter)?.abort(); loads.delete(filter);
    }
    function appendRows(list, page) {
        page.querySelectorAll('.selector-action').forEach(bindSelector);
        list.append(...page.children);
        list.dataset.more = page.dataset.more;
    }
    async function loadRows(filter, reset = false) {
        const list = filter === wsFilter ? workspaceList : body.querySelector('.picker-results');
        if (!list) return;
        const wasActive = activeRows.has(filter);
        if (reset) {
            cancelLoad(filter); selectRow(filter, null);
            list.replaceChildren(); list.scrollTop = 0; list.dataset.more = 'true';
        }
        if (loads.has(filter) || list.dataset.more !== 'true') return;
        const height = list.querySelector('a')?.getBoundingClientRect().height;
        const offset = list.childElementCount;
        const limit = reset || !height ? 18 : Math.min(18, Math.ceil((list.scrollTop + list.clientHeight) / height) + 9 - offset);
        if (limit <= 0) return;
        const controller = new AbortController(); loads.set(filter, controller);
        const url = new URL(list.dataset.url, location.href);
        for (const [k,v] of Object.entries({filter:filter.value, offset, limit})) url.searchParams.set(k,v);
        list.parentNode.querySelector('.picker-retry')?.remove();
        try {
            const response = await fetch(url, {signal:controller.signal});
            if (!response.ok) throw Error();
            const page = new DOMParser().parseFromString(await response.text(),'text/html').querySelector('.picker-results');
            if (controller.signal.aborted || !list.isConnected) return;
            appendRows(list, page);
            if (reset && wasActive) selectRow(filter, rowsFor(filter).find(el => el.matches('a')));
        } catch {
            if (!controller.signal.aborted && list.isConnected) {
                const retry = document.createElement('button');
                retry.type = 'button'; retry.className = 'picker-retry';
                retry.textContent = 'Could not load results. Retry';
                retry.onclick = () => { filter.focus(); loadRows(filter, reset); };
                list.after(retry);
            }
            return;
        } finally {
            if (loads.get(filter) === controller) loads.delete(filter);
        }
        if (list.clientHeight) loadRows(filter); // Catch up if scrolling continued during the request.
    }
    switcher.addEventListener('scroll', e => {
        if (e.target.matches?.('.picker-results')) loadRows(e.target === workspaceList ? wsFilter : revFilter);
    }, true);
    function enterRevisions() {
        const preferred = body.querySelector('.picker-results a[aria-current=true]') ?? body.querySelector('.viewing-commit, .working-copy[aria-current=true]') ?? body.querySelector('.working-copy') ?? rowsFor(revFilter)[0];
        selectRow(revFilter, preferred);
        (preferred ?? revFilter).focus();
    }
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
            e.composedPath().some(el => el.isContentEditable || el.matches?.('input, textarea, select, [role="textbox"]'))) return;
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
    wsFilter.addEventListener('input', () => { hide(); loadRows(wsFilter, true); });
    revFilter.addEventListener('input', () => loadRows(revFilter, true));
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
                if (!body.inert) enterRevisions();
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
        cancelLoad(revFilter);
        body.replaceChildren(content.cloneNode(true)); pane.hidden = false; alignPane();
        trigger.setAttribute('aria-expanded','true');
        if (focusPane) enterRevisions();
    }
    workspaceList.addEventListener('pointerover', e => {
        const row = e.target.closest('.workspace-option');
        if (row && e.pointerType === 'mouse' && !row.contains(e.relatedTarget)) show(row,false);
    });
    workspaceList.addEventListener('click', e => {
        const trigger = e.target.closest('.expand-revisions');
        if (trigger) { e.preventDefault(); show(trigger.closest('.workspace-option'),true); }
    });
    workspaceList.addEventListener('keydown', e => {
        const row = e.target.closest('.workspace-option');
        if (row && e.key === 'ArrowRight' && !e.target.matches('input')) { e.preventDefault(); show(row,true); }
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
        if (!pane.hidden && e.key === 'ArrowLeft' && (!e.target.matches('input') || (e.target === revFilter && !revFilter.value))) {
            e.preventDefault(); e.stopImmediatePropagation(); hide(true);
        }
    }, true);
    switcher.querySelector('.switch-options > .create-option')?.addEventListener('pointerenter', () => hide());
    switcher.addEventListener('toggle', () => {
        if (switcher.open) { wsFilter.focus(); return; }
        hide(); cancelLoad(wsFilter); cancelLoad(revFilter); selectRow(wsFilter, null); wsFilter.value = '';
        workspaceList.parentNode.querySelector('.picker-retry')?.remove();
        workspaceList.replaceChildren(); appendRows(workspaceList, initialWorkspaces.cloneNode(true)); workspaceList.scrollTop = 0;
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
                highlightPreviews(next);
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
