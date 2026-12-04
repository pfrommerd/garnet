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

    document.addEventListener('DOMContentLoaded', () => {
        const button = document.querySelector('.theme-toggle');
        const isDark = () => (root.dataset.theme ?? (system.matches ? 'dark' : 'light')) === 'dark';
        function update() {
            button.setAttribute('aria-pressed', String(isDark()));
            button.title = isDark() ? 'Switch to light mode' : 'Switch to dark mode';
            button.textContent = isDark() ? '☀' : '☾';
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
