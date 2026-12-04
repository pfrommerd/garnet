// One local worker serves source highlighting and all Markdown composers on the page.
let renderWorker, renderId = 0;
const renderJobs = new Map();
function renderLocal(data) {
    if (!renderWorker) {
        renderWorker = new Worker('/editor-asset?name=worker.js', {type:'module'});
        renderWorker.onmessage = ({data:{id, html, error}}) => {
            const job = renderJobs.get(id);
            if (!job) return;
            renderJobs.delete(id);
            if (error) job.reject(Error(error)); else job.resolve(html);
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

for (const form of document.querySelectorAll('form.file-editor')) {
    import('/editor-asset?name=editor.js').then(({mount}) => mount(form, renderLocal)).catch(console.error);
    const error = form.querySelector('.save-error'), submit = form.elements.commit;
    form.addEventListener('submit', async e => {
        e.preventDefault();
        if (submit.disabled) return;
        submit.disabled = true; error.hidden = true;
        try {
            const res = await fetch(form.action, {method:'POST', body:new URLSearchParams(new FormData(form))});
            if (!res.ok || !res.redirected) throw Error(await res.text() || 'Could not save file.');
            location.assign(res.url);
        } catch (err) {
            error.textContent = err.message; error.hidden = false; submit.disabled = false;
        }
    });
}
