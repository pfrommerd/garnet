// Wrap the server's match positions in <mark>, across whatever elements the
// syntax highlighter has put inside. Called again after a line is repainted.
function markSearchRuns(el) {
    if (!el.dataset.searchRuns) return;
    const spans = [];
    let offset = 0;
    for (const run of el.dataset.searchRuns.split(',')) {
        const [skip,take] = run.split(':').map(Number);
        spans.push([offset + skip, offset + skip + take]); offset += skip + take;
    }
    const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT), nodes = [];
    while (walker.nextNode()) nodes.push(walker.currentNode);
    let position = 0;
    for (const node of nodes) {
        const start = position, end = position += node.data.length;
        // Last first: wrapping splits the node, which leaves earlier offsets valid.
        for (const [from,to] of spans.filter(([from,to]) => from < end && to > start).reverse()) {
            const range = document.createRange();
            range.setStart(node, Math.max(from,start) - start); range.setEnd(node, Math.min(to,end) - start);
            range.surroundContents(document.createElement('mark'));
        }
    }
}
for (const el of document.querySelectorAll('[data-search-runs]')) markSearchRuns(el);

// The page, not the window, scrolls. Give it what the window had for free:
// keyboard scrolling without clicking first, and its position on Back or reload.
// Beside a file tree, the content column scrolls instead of the whole page.
function getFormUrl(form) {
    const url = new URL(form.action);
    url.search = new URLSearchParams(new FormData(form));
    return url;
}

const pageScroller = [document.querySelector('.file-tree + main'), document.querySelector('.page-grid')]
    .find(el => el && getComputedStyle(el).overflowY === 'auto');
if (pageScroller) {
    const key = () => `garnet.scroll:${location.pathname}${location.search}`;
    const kind = performance.getEntriesByType('navigation')[0]?.type;
    const selectionKey = 'garnet.scroll:revision-selection';
    const selectionForms = () => [...document.querySelectorAll('form.revision-selection')];
    const viewportTop = element => element.getBoundingClientRect().top - pageScroller.getBoundingClientRect().top;
    try {
        const saved = Number(sessionStorage.getItem(key()));
        if (saved && (kind === 'back_forward' || kind === 'reload')) pageScroller.scrollTop = saved;
        const selection = JSON.parse(sessionStorage.getItem(selectionKey));
        sessionStorage.removeItem(selectionKey);
        if (kind === 'navigate' && selection?.url === location.href) {
            if (typeof selection.cardTop === 'number') {
                // History starts a fresh window; keep the selected card in roughly
                // the same viewport position instead of restoring the old offset.
                const card = document.querySelector('.history-graph .history-card[data-current-commit="true"]');
                if (card) {
                    pageScroller.scrollTop += viewportTop(card) - selection.cardTop;
                    (card.querySelector('form.revision-selection button:not(:disabled)') ?? card.querySelector('a.summary'))
                        ?.focus({preventScroll: true});
                }
            } else {
                pageScroller.scrollTop = selection.top;
                selectionForms()[selection.index]?.querySelector('button')?.focus({preventScroll: true});
            }
        }
        window.addEventListener('pagehide', () => {
            try { sessionStorage.setItem(key(), String(pageScroller.scrollTop)); } catch { /* Storage unavailable. */ }
        });
    } catch { /* Storage unavailable. */ }
    document.addEventListener('submit', event => {
        const form = event.target;
        if (!form.matches('form.revision-selection') || event.defaultPrevented) return;
        const url = getFormUrl(form);
        const card = form.closest('.history-card');
        const position = card ? {cardTop: viewportTop(card)} : {
            top: pageScroller.scrollTop, index: selectionForms().indexOf(form),
        };
        try {
            sessionStorage.setItem(selectionKey, JSON.stringify({url: url.href, ...position}));
        } catch { /* Storage unavailable. */ }
    });
    pageScroller.tabIndex = -1;
    if (document.activeElement === document.body) pageScroller.focus({preventScroll: true});
}

const treeWidthKey = 'garnet.fileViewer.width';
function initTreeDivider(root) {
    const divider = root.querySelector('.tree-divider');
    if (!divider) return;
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
    const observer = new ResizeObserver(syncRange);
    observer.observe(grid);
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
    return () => observer.disconnect();
}
document.addEventListener('click', async event => {
    if (!event.target.closest('.file-tree, .diff-tree')) return;
    // A changed-files tree has no directory pages, so its folder names toggle too.
    const toggle = event.target.closest('button[data-branch]') ?? event.target.closest('.tree-label')?.previousElementSibling;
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

// The changed-files tree marks whichever diff is at the top of the viewport.
function initDiffTree(root, jumpToPath) {
    const diffTree = root.querySelector('.diff-tree');
    if (!diffTree) return;
    const panels = [...root.querySelectorAll('.diff-files .patch')];
    const links = new Map([...diffTree.querySelectorAll('a[href^="#diff-"]')].map(a => [a.getAttribute('href').slice(1), a]));
    let current;
    const mark = id => {
        const link = links.get(id);
        if (!link || link === current) return;
        current?.setAttribute('aria-current', 'false');
        link.setAttribute('aria-current', 'page');
        // Keep the mark in view without moving the page itself.
        const pane = diffTree.querySelector('.diff-tree-scroll'), box = link.getBoundingClientRect(), frame = pane.getBoundingClientRect();
        if (box.top < frame.top) pane.scrollTop -= frame.top - box.top;
        else if (box.bottom > frame.bottom) pane.scrollTop += box.bottom - frame.bottom;
        current = link;
    };
    const visible = new Set();
    const observer = new IntersectionObserver(entries => {
        for (const entry of entries) entry.isIntersecting ? visible.add(entry.target) : visible.delete(entry.target);
        const top = panels.find(panel => visible.has(panel));
        if (top) mark(top.id);
    }, {rootMargin: '0px 0px -60% 0px'});
    for (const panel of panels) observer.observe(panel);
    // A link to one file's diff arrives with ?path= and no fragment.
    const path = new URLSearchParams(location.search).get('path');
    if (jumpToPath && path && !location.hash) panels.find(panel => panel.dataset.path === path)?.scrollIntoView();
    return () => observer.disconnect();
}

function initFloatingEvolution(root) {
    const floating = root.querySelector('.history-evolution-pinned');
    if (!floating || !('IntersectionObserver' in window)) return;
    floating.setAttribute('data-follow-scroll', '');
    const inline = root.querySelector('#history-inline-version');
    if (!inline) return;
    const setVisible = visible => floating.toggleAttribute('data-inline-visible', visible);
    const scroller = pageScroller ?? document.scrollingElement;
    const scrollTarget = pageScroller ?? window;
    const inView = (shift = 0) => {
        const bounds = inline.getBoundingClientRect();
        const frame = pageScroller?.getBoundingClientRect();
        return bounds.bottom - shift > (frame?.top ?? 0) && bounds.top - shift < (frame?.bottom ?? innerHeight);
    };
    const updateSlot = () => {
        if (scroller.scrollTop > 1) return;
        // Measure where the log entry would be without the slot. Once scrolling,
        // keep that layout: the floating card can show without pushing rows down.
        floating.toggleAttribute('data-collapse-slot', inView(floating.offsetHeight));
        setVisible(inView());
    };
    updateSlot();
    setVisible(inView());
    scrollTarget.addEventListener('scroll', updateSlot, {passive: true});
    window.addEventListener('resize', updateSlot);
    const observer = new IntersectionObserver(([entry]) => setVisible(entry.isIntersecting), {root: pageScroller ?? null});
    observer.observe(inline);
    return () => {
        observer.disconnect();
        scrollTarget.removeEventListener('scroll', updateSlot);
        window.removeEventListener('resize', updateSlot);
    };
}

let cleanRevisionView = [initTreeDivider(document), initDiffTree(document, true), initFloatingEvolution(document)];
const evolutionMain = document.querySelector('main:has(.history-graph, .commit-evolution-row)');
if (evolutionMain?.querySelector('.history-graph, form.history-clock')) {
    const kind = evolutionMain.querySelector('.history-graph') ? 'history' : 'commit';
    const toggleSelector = 'form.history-clock button';
    const rowSelector = '.history-graph-entry, .commit-evolution-row';
    const cardSelector = '.history-card, .commit-detail';
    const defaultRow = root => root.querySelector('#history-clock')?.closest(rowSelector)
        ?? root.querySelector('.history-card[data-current-commit="true"], .commit-detail')?.closest(rowSelector);
    const pageKey = url => url.pathname + url.search;
    const motion = matchMedia('(prefers-reduced-motion: reduce)');
    let showing = new URL(location.href), pending, animation;
    history.scrollRestoration = 'manual';

    async function changeEvolution(url, control) {
        pending?.abort();
        const request = pending = new AbortController();
        const fragmentUrl = new URL(url);
        fragmentUrl.hash = '';
        fragmentUrl.searchParams.set('fragment', 'evolution');
        try {
            const response = await fetch(fragmentUrl, {signal: request.signal});
            if (!response.ok) throw Error();
            const doc = new DOMParser().parseFromString(await response.text(), 'text/html');
            const fragment = doc.querySelector(`[data-evolution-fragment="${kind}"]`);
            if (!fragment) throw Error();
            if (request.signal.aborted) return;
            const oldRow = control?.closest(rowSelector) ?? defaultRow(evolutionMain);
            const oldId = oldRow?.dataset.historyCommit;
            const stepping = control?.matches('a[data-evolution]') ||
                (showing.searchParams.has('evolution') && url.searchParams.has('evolution') && showing.pathname !== url.pathname);
            const oldInline = oldRow?.closest('.history-graph');
            const nextId = stepping ? url.pathname.split('/').at(-1) : oldId;
            const inlineRow = nextId && fragment.querySelector(`.history-graph [data-history-commit="${CSS.escape(nextId)}"]`);
            const newRow = (oldInline && inlineRow) || defaultRow(fragment) || inlineRow;
            const toggling = showing.searchParams.has('evolution') !== url.searchParams.has('evolution');
            const growing = kind === 'history' && ['offset', 'count'].some(key => showing.searchParams.get(key) !== url.searchParams.get(key));
            const more = control?.dataset.historyMore;
            let oldAnchor = oldRow, newAnchor = newRow;
            if (kind === 'history' && (growing || toggling || (stepping && oldInline && !inlineRow))) {
                // Preserve a visible log entry, not the separate version card or a load button that moves.
                const shown = [...evolutionMain.querySelectorAll('.history-graph [data-history-commit]')];
                if (more === 'older') shown.reverse();
                const top = pageScroller?.getBoundingClientRect().top ?? 0;
                const bottom = pageScroller?.getBoundingClientRect().bottom ?? innerHeight;
                oldAnchor = newAnchor = null;
                for (const row of shown) {
                    const bounds = row.getBoundingClientRect();
                    if (bounds.bottom <= top || bounds.top >= bottom) continue;
                    const match = fragment.querySelector(`.history-graph [data-history-commit="${CSS.escape(row.dataset.historyCommit)}"]`);
                    if (match) {
                        oldAnchor = row;
                        newAnchor = match;
                        break;
                    }
                }
            }
            const swap = () => {
                if (request.signal.aborted) return;
                const oldTop = oldAnchor?.querySelector(cardSelector)?.getBoundingClientRect().top;
                const scroller = pageScroller ?? document.scrollingElement;
                const oldScroll = scroller.scrollTop;
                const focus = control && (document.activeElement === control || document.activeElement === document.body);
                for (const clean of cleanRevisionView) clean?.();
                forgetPreviews(evolutionMain);
                evolutionMain.replaceChildren(...fragment.childNodes);
                if (control) history.pushState(null, '', url);
                showing = url;
                highlightPreviews(evolutionMain);
                const newTop = newAnchor?.querySelector(cardSelector)?.getBoundingClientRect().top;
                if (kind === 'history' && oldScroll <= 1) {
                    scroller.scrollTop = 0;
                } else {
                    scroller.scrollTop = oldTop != null && newTop != null
                        ? scroller.scrollTop + newTop - oldTop : oldScroll;
                }
                cleanRevisionView = [initTreeDivider(evolutionMain), initDiffTree(evolutionMain, false), initFloatingEvolution(evolutionMain)];
                if (focus) {
                    const direction = control.dataset.evolution;
                    const focusRow = newRow?.closest('.history-evolution-pinned[data-inline-visible]')
                        ? evolutionMain.querySelector('#history-inline-version') : newRow;
                    const arrow = direction && focusRow?.querySelector(`a[data-evolution="${direction}"]`);
                    const load = more && (newAnchor?.querySelector('a.summary') || evolutionMain.querySelector(`[data-history-more="${more}"]`));
                    (load || arrow || (focusRow ?? evolutionMain).querySelector(toggleSelector))?.focus({preventScroll: true});
                }
            };
            animation?.skipTransition();
            if (toggling && !motion.matches && document.startViewTransition) {
                const row = url.searchParams.has('evolution') ? newRow : oldRow;
                row?.setAttribute('data-evolution-transition', '');
                const transition = animation = document.startViewTransition(swap);
                const clear = () => {
                    if (animation === transition || !row?.isConnected) row?.removeAttribute('data-evolution-transition');
                    if (animation === transition) animation = null;
                };
                transition.finished.then(clear, clear);
                await transition.updateCallbackDone;
            } else {
                swap();
            }
        } catch {
            if (request.signal.aborted) return;
            if (!control) history.replaceState(history.state, '', showing);
            let message = evolutionMain.querySelector('.evolution-load-error');
            if (!message) {
                message = document.createElement('p');
                message.className = 'panel message evolution-load-error';
                message.setAttribute('role', 'alert');
                evolutionMain.prepend(message);
            }
            message.textContent = control?.dataset.historyMore ? 'Could not load more commits. Try again.' : 'Could not load change evolution. Try again.';
        }
    }

    evolutionMain.addEventListener('click', e => {
        const control = e.target.closest('a[data-evolution], a[data-history-more]');
        if (!control || e.defaultPrevented || e.button !== 0 || e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
        e.preventDefault();
        changeEvolution(new URL(control.href), control);
    });
    evolutionMain.addEventListener('submit', e => {
        if (e.defaultPrevented || !e.target.matches('form.history-clock')) return;
        e.preventDefault();
        changeEvolution(getFormUrl(e.target), e.submitter ?? e.target.querySelector('button'));
    });
    evolutionMain.addEventListener('keydown', e => {
        if (e.defaultPrevented || e.isComposing || e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
        const direction = e.key === 'ArrowLeft' ? 'older' : e.key === 'ArrowRight' ? 'newer' : null;
        const control = direction && e.target.closest(rowSelector)?.querySelector(`a[data-evolution="${direction}"]`);
        if (control) {
            e.preventDefault();
            control.click();
        }
    });
    window.addEventListener('popstate', () => {
        const url = new URL(location.href);
        if (url.pathname.startsWith(`/${kind}/`) && pageKey(url) !== pageKey(showing)) changeEvolution(url);
        else pending?.abort();
    });
}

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
document.querySelector('.search-revisions')?.addEventListener('formdata', e => e.formData.set('q', input.value));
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
    if (!focused || focused === document.body || focused === pageScroller) return;
    e.preventDefault();
    const picker = focused.closest('.switcher');
    if (picker) {
        for (const panel of picker.querySelectorAll('.selector-action[open]')) panel.open = false;
        picker.open = false;
    }
    focused.closest('[popover]:popover-open')?.hidePopover();
    // Closing a popover can restore focus to its trigger.
    document.activeElement?.blur();
    pageScroller?.focus({preventScroll: true});
});
document.addEventListener('click', e => {
    const label = e.target.closest('.create-label');
    if (label) label.parentElement.querySelector('summary').click();
    const copy = e.target.closest('[data-copy]');
    if (copy) copyText(copy.dataset.copy).then(() => {
        const label = copy.dataset.label ??= copy.getAttribute('aria-label');
        copy.classList.add('copied');
        copy.setAttribute('aria-label', 'Copied');
        clearTimeout(copy.copiedTimer);
        copy.copiedTimer = setTimeout(() => {
            copy.classList.remove('copied');
            copy.setAttribute('aria-label', label);
        }, 1500);
    }, () => {});
});
// The async clipboard API needs a secure context; `gn web --host` may serve plain HTTP.
async function copyText(text) {
    if (navigator.clipboard) return navigator.clipboard.writeText(text);
    const area = document.createElement('textarea');
    area.value = text;
    area.style.cssText = 'position:fixed;opacity:0';
    document.body.append(area);
    area.select();
    const copied = document.execCommand('copy');
    area.remove();
    if (!copied) throw new Error('copy failed');
}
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
        // A new filter keeps the old rows on screen until its results arrive;
        // emptying the list first makes the picker collapse and flicker.
        if (reset) cancelLoad(filter);
        else if (loads.has(filter) || list.dataset.more !== 'true') return;
        const height = list.querySelector('a')?.getBoundingClientRect().height;
        const offset = reset ? 0 : list.childElementCount;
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
            if (reset) { selectRow(filter, null); list.replaceChildren(); list.scrollTop = 0; }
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
