(() => {
    const root = document.documentElement;
    const key = 'garnet-theme';
    const system = matchMedia('(prefers-color-scheme: dark)');
    try {
        const saved = localStorage.getItem(key);
        if (saved === 'light' || saved === 'dark') root.dataset.theme = saved;
    } catch { /* Storage may be disabled. */ }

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
