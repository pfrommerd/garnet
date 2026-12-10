// The directory view renders one shared action menu and edit popup.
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
        function position(pane, anchor) {
            const rect = anchor.getBoundingClientRect();
            const gap = 4;
            pane.style.left = `${Math.max(gap, Math.min(rect.right - pane.offsetWidth, innerWidth - pane.offsetWidth - gap))}px`;
            pane.style.top = `${rect.bottom + gap + pane.offsetHeight <= innerHeight ? rect.bottom + gap : Math.max(gap, rect.top - pane.offsetHeight - gap)}px`;
        }
        menu.addEventListener('toggle', () => {
            if (!menu.matches(':popover-open')) return;
            position(menu, trigger);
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
        const pane = document.getElementById('file-action-pane');
        let anchor;
        new ResizeObserver(() => {
            if (pane.matches(':popover-open')) position(pane, anchor);
        }).observe(pane);
        function openAction(action) {
            anchor = trigger;
            menu.hidePopover();
            const form = document.getElementById(`file-${action}-editor`).content.firstElementChild.cloneNode(true);
            for (const field of ['workspace', 'reference', 'base', 'path']) form.elements[field].value = anchor.dataset[field];
            const input = form.elements.filename;
            const cancel = form.querySelector('[data-cancel]');
            if (action === 'rename') {
                pane.setAttribute('aria-label', 'Rename entry');
                pane.removeAttribute('aria-describedby');
                const original = anchor.dataset.path.split('/').pop();
                input.value = original;
                const validate = () => input.setCustomValidity(input.value === original ? 'Enter a new name.' : '');
                input.addEventListener('input', validate);
                validate();
            } else {
                pane.setAttribute('aria-label', 'Delete entry');
                pane.setAttribute('aria-describedby', 'file-delete-warning');
                const suffix = anchor.dataset.kind === 'Directory' ? ' and all its contents' : '';
                form.querySelector('#file-delete-warning').textContent = `Delete “${anchor.dataset.path}”${suffix}?`;
            }
            const close = () => { pane.hidePopover(); anchor.focus(); };
            cancel.onclick = close;
            form.addEventListener('keydown', event => {
                if (event.key === 'Escape') { event.preventDefault(); close(); }
            });
            pane.replaceChildren(form);
            pane.showPopover();
            position(pane, anchor);
            bindRebaseForm(form);
            if (input) {
                input.focus();
                input.select();
            } else {
                cancel.focus();
            }
        }
        rename.onclick = () => openAction('rename');
        remove.onclick = () => openAction('delete');
    }
}
