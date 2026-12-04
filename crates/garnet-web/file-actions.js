// The directory view renders one shared action menu and inline editor template.
{
    const menu = document.getElementById('file-action-menu');
    if (menu) {
        const rename = menu.querySelector('[data-action=rename]');
        const remove = menu.querySelector('[data-action=delete]');
        let trigger;
        for (const button of document.querySelectorAll('.entry-actions')) {
            button.addEventListener('click', () => {
                if (trigger !== button && menu.matches(':popover-open')) menu.hidePopover();
                trigger = button;
            });
        }
        menu.addEventListener('toggle', () => {
            if (!menu.matches(':popover-open')) return;
            const rect = trigger.getBoundingClientRect();
            const gap = 4;
            menu.style.left = `${Math.max(gap, Math.min(rect.right - menu.offsetWidth, innerWidth - menu.offsetWidth - gap))}px`;
            menu.style.top = `${rect.bottom + gap + menu.offsetHeight <= innerHeight ? rect.bottom + gap : Math.max(gap, rect.top - menu.offsetHeight - gap)}px`;
            rename.focus();
        });
        menu.addEventListener('keydown', event => {
            const target = {ArrowDown: event.target === rename ? remove : rename,
                ArrowUp: event.target === remove ? rename : remove, Home: rename, End: remove}[event.key];
            if (target) { event.preventDefault(); target.focus(); }
        });
        menu.addEventListener('focusout', event => {
            if (event.relatedTarget && !menu.contains(event.relatedTarget) && menu.matches(':popover-open')) menu.hidePopover();
        });
        async function submit(button, action, filename = '') {
            const {workspace, reference, base, path} = button.dataset;
            button.disabled = true;
            try {
                const res = await fetch('/files/save', {method: 'POST', body: new URLSearchParams({workspace, reference, base, path, action, filename})});
                if (!res.ok || !res.redirected) throw Error(await res.text() || 'Could not update entry.');
                location.assign(res.url);
            } catch (error) { alert(error.message); button.disabled = false; }
        }
        remove.onclick = () => {
            const button = trigger;
            menu.hidePopover();
            const suffix = button.dataset.kind === 'Directory' ? ' and all its contents' : '';
            if (confirm(`Delete “${button.dataset.path}”${suffix}?`)) submit(button, 'delete');
        };
        rename.onclick = () => {
            const button = trigger;
            menu.hidePopover();
            const link = button.closest('tr,li').querySelector('a');
            const form = document.getElementById('file-rename-editor').content.firstElementChild.cloneNode(true);
            const icon = link.querySelector('.file-icon');
            if (icon) form.prepend(icon.cloneNode(true));
            const input = form.elements.filename;
            const original = button.dataset.path.split('/').pop();
            input.value = original;
            const close = () => { input.onblur = null; form.replaceWith(link); };
            input.onblur = () => { if (!button.disabled) close(); };
            form.onkeydown = event => {
                if (event.key === 'Escape' && !button.disabled) { event.preventDefault(); close(); button.focus(); }
            };
            form.onsubmit = event => {
                event.preventDefault();
                if (button.disabled) return;
                if (input.value === original) { close(); button.focus(); }
                else submit(button, 'rename', input.value);
            };
            link.replaceWith(form);
            input.focus();
            input.select();
        };
    }
}
