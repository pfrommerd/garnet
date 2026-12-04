// Keep the native textarea mounted: switching tabs must not replace the draft or undo history.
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
    let request, scroll = 0;
    async function select(index) {
        request?.abort();
        if (!writePanel.hidden) scroll = field.scrollTop;
        writePanel.hidden = index === 1; preview.hidden = index === 0;
        for (const [n, tab] of tabs.entries()) {
            tab.setAttribute('aria-selected', String(n === index)); tab.tabIndex = n === index ? 0 : -1;
        }
        if (index === 0) { field.scrollTop = scroll; return; }
        if (!field.value.trim()) { preview.textContent = 'Nothing to preview.'; return; }
        const controller = request = new AbortController();
        preview.replaceChildren(); preview.setAttribute('aria-busy', 'true');
        const loadingTimer = setTimeout(() => {
            if (!controller.signal.aborted) preview.textContent = 'Loading preview…';
        }, 300);
        try {
            const res = await fetch('/markdown/preview', {method: 'POST', body: new URLSearchParams({markdown:field.value}), signal: controller.signal});
            if (!res.ok) throw Error('Could not render preview.');
            const html = await res.text();
            if (!controller.signal.aborted) preview.innerHTML = html; // Same sanitized HTML as the saved page.
        } catch (err) {
            if (!controller.signal.aborted) preview.textContent = err.message;
        } finally {
            clearTimeout(loadingTimer);
            if (request === controller) preview.removeAttribute('aria-busy');
        }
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
    field.addEventListener('invalid', () => select(0));
}

for (const form of document.querySelectorAll('form.file-editor')) {
    const error = form.querySelector('.save-error'), submit = form.querySelector('button[type=submit]');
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
