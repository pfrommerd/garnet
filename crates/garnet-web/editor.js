// One local worker serves source highlighting and all Markdown composers on the page.
let renderWorker, renderId = 0;
const renderJobs = new Map();
function renderLocal(data) {
    if (!renderWorker) {
        renderWorker = new Worker('/editor-asset?name=worker.js', {type:'module'});
        renderWorker.onmessage = ({data:{id, html, lines, error}}) => {
            const job = renderJobs.get(id);
            if (!job) return;
            renderJobs.delete(id);
            if (error) job.reject(Error(error)); else job.resolve(lines ?? html);
        };
        renderWorker.onerror = () => {
            for (const job of renderJobs.values()) job.reject(Error('Could not load the local renderer.'));
            renderJobs.clear(); renderWorker.terminate(); renderWorker = null;
        };
    }
    return new Promise((resolve,reject) => {
        const id = ++renderId;
        renderJobs.set(id,{resolve,reject}); renderWorker.postMessage({...data,id});
    });
}

// The plain response is already readable. Highlight full source versions in the
// worker for multiline context, but only insert token elements near the viewport.
const pendingPaint = new WeakMap();
const paintObserver = new IntersectionObserver(entries => {
    for (const {target,isIntersecting} of entries) {
        if (!isIntersecting) continue;
        paintObserver.unobserve(target);
        pendingPaint.get(target)?.(); pendingPaint.delete(target);
    }
}, {rootMargin:'250px'});
function nearViewport(element, paint) {
    if (!element.isConnected) return;
    pendingPaint.set(element,paint); paintObserver.observe(element);
}
function forgetPreviews(root) {
    for (const element of root.querySelectorAll('[data-source-path], code[data-fence-language], [data-old], [data-new], .source li > code')) {
        if (pendingPaint.delete(element)) paintObserver.unobserve(element);
    }
}
async function paintLines(path,text,cells,lineNumber) {
    const lines = await renderLocal({kind:'lines',path,text});
    if (!lines) return;
    cells.forEach((cell,i) => {
        const html = lines[lineNumber(cell,i)];
        if (html?.includes('<a-')) nearViewport(cell, () => { cell.innerHTML = html; markSearchRuns(cell); });
    });
}
function highlightPreviews(root) {
    for (const block of root.querySelectorAll('[data-source-path]:not([data-prehighlighted]), code[data-fence-language]')) {
        nearViewport(block, () => {
            const path = block.dataset.sourcePath;
            if (block.matches('code')) {
                renderLocal({kind:'fence',language:block.dataset.fenceLanguage,text:block.textContent})
                    .then(html => { if (html) block.innerHTML = html; }).catch(()=>{});
            } else if (block.matches('.source') && !block.querySelector('template[data-version]')) {
                const cells = [...block.querySelectorAll('li > code')];
                paintLines(path,cells.map(cell=>cell.textContent).join('\n'),cells,(_,i)=>i).catch(()=>{});
            } else {
                for (const version of block.querySelectorAll('template[data-version]')) {
                    const side = version.dataset.version;
                    const cells = block.querySelectorAll(`[data-${side}]`);
                    if (cells.length) paintLines(path,version.content.textContent,cells,cell=>Number(cell.dataset[side])).catch(()=>{});
                }
            }
        });
    }
}
requestAnimationFrame(() => highlightPreviews(document));

// Keep the write panel mounted so switching tabs preserves the selection and undo history.
for (const [i, header] of [...document.querySelectorAll('.composer-header')].entries()) {
    const box = header.parentElement;
    const field = box.querySelector('textarea');
    const preview = box.querySelector('.draft-preview');
    const [writeTab, previewTab] = header.querySelectorAll('[role=tab]');
    const tabs = [writeTab, previewTab];
    const writePanel = document.createElement('div');
    field.before(writePanel); writePanel.append(field);
    writePanel.setAttribute('role', 'tabpanel');
    for (const [index, panel] of [writePanel, preview].entries()) {
        const tab = tabs[index];
        tab.id = `draft-${i}-tab-${index}`; panel.id = `draft-${i}-panel-${index}`;
        tab.setAttribute('aria-controls', panel.id); panel.setAttribute('aria-labelledby', tab.id);
    }
    header.hidden = false;
    let latest, debounce, scroll = 0;
    async function refresh() {
        const text = field.value;
        if (text === latest) return;
        latest = text;
        preview.setAttribute('aria-busy','true');
        try {
            if (!text.trim()) { preview.textContent='Nothing to preview.'; return; }
            const html = await renderLocal({kind:'markdown', text});
            if (field.value === text) preview.innerHTML = html; // Shared Rust renderer escapes raw HTML.
        } catch (err) {
            if (field.value === text) { preview.textContent=err.message; latest=undefined; }
        } finally { if (field.value === text) preview.removeAttribute('aria-busy'); }
    }
    field.addEventListener('input', () => {
        latest = undefined;
        clearTimeout(debounce);
        if (!header.hidden) debounce = setTimeout(refresh, 220);
    });
    function select(index) {
        if (!writePanel.hidden) scroll = field.scrollTop;
        writePanel.hidden = index === 1; preview.hidden = index === 0;
        for (const [n, tab] of tabs.entries()) {
            tab.setAttribute('aria-selected', String(n === index)); tab.tabIndex = n === index ? 0 : -1;
        }
        if (index === 0) { field.scrollTop = scroll; return; }
        clearTimeout(debounce); refresh();
    }
    tabs.forEach((tab, index) => {
        tab.addEventListener('click', () => select(index));
        tab.addEventListener('keydown', e => {
            if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(e.key)) return;
            e.preventDefault();
            const next = e.key === 'Home' ? 0 : e.key === 'End' ? 1 : 1-index;
            tabs[next].focus(); select(next);
        });
    });
    const filename = field.form?.elements.filename;
    if (filename) {
        const updateTabs = () => {
            header.hidden = !/\.(md|markdown|mdown|mkd)$/i.test(filename.value);
            if (header.hidden && writePanel.hidden) select(0);
        };
        filename.addEventListener('input', updateTabs);
        updateTabs();
    }
    field.addEventListener('invalid', () => select(0));
}

const pendingRebaseCounts = new Map();
async function fetchRebaseCount(form) {
    const query = new URLSearchParams();
    for (const field of ['workspace', 'reference', 'base']) query.set(field, form.elements[field].value);
    const url = `/edit-impact?${query}`;
    if (!pendingRebaseCounts.has(url)) {
        const pending = fetch(url).then(async res => {
            const body = await res.text();
            if (!res.ok) throw Error(body || 'Could not check which commits will be rebased.');
            if (!/^\d+$/.test(body)) throw Error('Could not read the rebase count.');
            return Number(body);
        }).finally(() => pendingRebaseCounts.delete(url));
        pendingRebaseCounts.set(url, pending);
    }
    return pendingRebaseCounts.get(url);
}

function bindRebaseForm(form) {
    const error = form.querySelector('.save-error');
    const buttons = [...form.elements].filter(el => el.hasAttribute('data-rebase-label'));
    const labels = buttons.map(button => button.textContent.trim());
    let count, saving = false;
    function showError(message) {
        error.textContent = message;
        error.hidden = !message;
    }
    function updateButtons() {
        for (const [index, button] of buttons.entries()) {
            button.disabled = saving || count === undefined;
            button.textContent = count > 0
                ? `${button.dataset.rebaseLabel} and rebase ${count} ${count === 1 ? 'commit' : 'commits'}`
                : labels[index];
        }
    }
    async function loadCount() {
        count = undefined;
        updateButtons();
        try {
            count = await fetchRebaseCount(form);
        } catch (error) {
            showError(error.message);
        } finally {
            updateButtons();
        }
    }
    form.addEventListener('submit', async event => {
        event.preventDefault();
        if (saving || count === undefined) return;
        const data = new FormData(form, event.submitter ?? buttons[0]);
        data.set('expected_descendants', count);
        saving = true;
        showError('');
        updateButtons();
        try {
            // An input named "action" can shadow form.action.
            const res = await fetch(form.getAttribute('action'), {method:'POST', body:new URLSearchParams(data)});
            if (res.status === 409) {
                showError(await res.text());
                await loadCount();
                return;
            }
            if (!res.ok || !res.redirected) throw Error(await res.text() || 'Could not save changes.');
            location.assign(res.url);
            return;
        } catch (error) {
            showError(error.message);
        } finally {
            saving = false;
            updateButtons();
        }
    });
    loadCount();
}

for (const form of document.querySelectorAll('form.file-editor')) {
    import('/editor-asset?name=editor.js').then(({mount}) => mount(form, renderLocal)).catch(console.error);
}
for (const form of document.querySelectorAll('form[data-rebase-form]')) bindRebaseForm(form);
