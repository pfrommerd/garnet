(() => {
    const root = document.documentElement;
    const key = 'garnet-theme';
    const system = matchMedia('(prefers-color-scheme: dark)');
    try {
        const saved = localStorage.getItem(key);
        if (saved === 'light' || saved === 'dark') root.dataset.theme = saved;
    } catch { /* Storage may be disabled. */ }

    // This script runs in <head>, before the file tree's first layout.
    function restoreTreeWidth() {
        try {
            const width = Number(localStorage.getItem('garnet.fileViewer.width'));
            if (Number.isFinite(width) && width >= 160) root.style.setProperty('--file-tree-track', `min(${width - 12}px, 50%)`);
            else root.style.removeProperty('--file-tree-track');
        } catch { /* Resizing still works without storage. */ }
    }
    restoreTreeWidth();
    window.addEventListener('pageshow', event => { if (event.persisted) restoreTreeWidth(); });

    // The page scrolls beneath a fixed header. Reserve the scrollbar's width in
    // the header so both keep the same columns.
    // Only read the remembered width here: measuring would force a layout before
    // the stylesheet arrives, and the browser then paints a blank page mid-navigation.
    const gutterKey = 'garnet.scrollbarWidth';
    try {
        const width = Number(localStorage.getItem(gutterKey));
        if (width > 0 && width < 64) root.style.setProperty('--scrollbar-width', `${width}px`);
    } catch { /* Measured below instead. */ }

    document.addEventListener('DOMContentLoaded', () => {
        // Sticky side panes fill the scrolling area, whatever the header's height.
        // Whichever element scrolls: the content column beside a file tree, else the page.
        const page = [document.querySelector('.file-tree + main'), document.querySelector('.page-grid')]
            .find(el => el && getComputedStyle(el).overflowY === 'auto');
        if (page) new ResizeObserver(([entry]) => {
            // Round down: clientHeight rounds to nearest, and a pane a fraction of a
            // pixel taller than the page gives it a scrollbar with nothing to scroll.
            root.style.setProperty('--page-height', `${Math.floor(entry.contentRect.height)}px`);
            const gutter = page.offsetWidth - page.clientWidth;
            if (root.style.getPropertyValue('--scrollbar-width') === `${gutter}px`) return;
            root.style.setProperty('--scrollbar-width', `${gutter}px`);
            try { localStorage.setItem(gutterKey, String(gutter)); } catch { /* Session only. */ }
        }).observe(page);
        const button = document.querySelector('.theme-toggle');
        const isDark = () => (root.dataset.theme ?? (system.matches ? 'dark' : 'light')) === 'dark';
        function update() {
            const dark = isDark();
            button.setAttribute('aria-pressed', String(dark));
            button.dataset.state = dark ? 'on' : 'off';
            button.title = dark ? 'Switch to light mode' : 'Switch to dark mode';
            button.textContent = dark ? '☀' : '☾';
        }
        button.addEventListener('click', () => {
            root.dataset.theme = isDark() ? 'light' : 'dark';
            try { localStorage.setItem(key, root.dataset.theme); } catch { /* Session only. */ }
            update();
        });
        system.addEventListener('change', update);
        update();
        button.hidden = false;
    });
})();
