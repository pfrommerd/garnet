// Usage: node bench-tree.cjs http://localhost:PORT/tree/WORKSPACE/master
// Optional sibling bookmarks: SNAPSHOT (identical tree, parentless commit) and
// PLAIN (contains a byte-for-byte defs.txt next to defs.rs). See README.md.
const { chromium } = require('playwright-core');
const base = new URL(process.argv[2]);
const runs = Number(process.env.RUNS || 10);
if (!Number.isInteger(runs) || runs < 1) throw Error('RUNS must be a positive integer');
base.pathname = base.pathname.replace(/\/$/, '');
const url = (path, bookmark) => {
    const u = new URL(base);
    if (bookmark) u.pathname = u.pathname.replace(/[^/]+$/, encodeURIComponent(bookmark));
    if (path) u.pathname += '/' + path;
    return u.href;
};
const cases = [
    ['root', url('')], ['crates', url('crates')], ['flags', url('crates/core/flags')],
    ['small Rust', url('crates/core/logger.rs')], ['large Rust', url('crates/core/flags/defs.rs')],
];
if (process.env.SNAPSHOT) for (const path of ['', 'crates/core/flags'])
    cases.push([`snapshot ${path || 'root'}`, url(path, process.env.SNAPSHOT)]);
if (process.env.PLAIN) for (const ext of ['rs', 'txt'])
    cases.push([`control defs.${ext}`, url('crates/core/flags/defs.' + ext, process.env.PLAIN)]);

async function main() {
    const browser = await chromium.launch({executablePath: process.env.CHROME, args: ['--disable-gpu']});
    try {
        const page = await browser.newPage();
        const samples = new Map();
        function record(name, row, round) {
            if (!samples.has(name)) samples.set(name, []);
            if (round) samples.get(name).push(row);
        }
        for (let round = 0; round <= runs; round++) {
            for (const [name, href] of cases) {
                // Normalize the outgoing document: tearing down the previous large
                // highlighted file can otherwise distort the next page's paint.
                await page.goto('about:blank');
                const response = await page.goto(href);
                if (!response.ok()) throw Error(`${response.status()} ${href}`);
                await page.waitForFunction(() => performance.getEntriesByName('first-contentful-paint').length);
                const row = await page.evaluate(() => {
                    const n = performance.getEntriesByType('navigation')[0];
                    const paint = performance.getEntriesByName('first-contentful-paint')[0].startTime;
                    return [n.responseStart - n.requestStart, n.responseEnd - n.responseStart,
                        paint, n.decodedBodySize / 1024];
                });
                record(name, row, round);
            }
            await page.goto(url('crates/core/main.rs'));
            const button = page.getByRole('button', {name: 'Toggle flags', exact: true});
            const row = await button.evaluate(async button => {
                if (button.getAttribute('aria-expanded') !== 'false') throw Error('expected closed branch');
                const start = performance.now();
                await new Promise((resolve, reject) => {
                    const timer = setTimeout(() => reject(Error('branch did not expand')), 30000);
                    const observer = new MutationObserver(() => {
                        if (button.getAttribute('aria-expanded') === 'true') {
                            observer.disconnect(); clearTimeout(timer); resolve();
                        }
                    });
                    observer.observe(button, {attributes: true});
                    button.click();
                });
                const elapsed = performance.now() - start;
                const href = new URL(button.dataset.branch, location.href).href;
                const n = performance.getEntriesByName(href).at(-1);
                return [n.responseStart - n.requestStart, n.responseEnd - n.responseStart,
                    elapsed, n.decodedBodySize / 1024];
            });
            record('expand flags', row, round);
        }
        console.log('case\tTTFB ms\tbody ms\tFCP* ms\tp95 FCP* ms\tHTML KiB');
        const q = (rows, i, p) => rows.map(row => row[i]).sort((a,b) => a-b)[Math.ceil(rows.length*p)-1].toFixed(1);
        for (const [name, rows] of samples) console.log([name, q(rows,0,.5), q(rows,1,.5),
            q(rows,2,.5), q(rows,2,.95), q(rows,3,.5)].join('\t'));
        console.log('*Navigation start to first contentful paint; for expand, click to DOM insertion. One warm-up round excluded.');
    } finally { await browser.close(); }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
