// node measure.mjs <fresh local Garnet store> <single-tip input.git>
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import assert from 'node:assert/strict';

const [root, repo] = process.argv.slice(2);
function git(args, input) {
  return execFileSync('git', ['-C', repo, ...args], { input, encoding: 'utf8' });
}
const ids = git(['rev-list', '--objects', '--no-object-names', 'HEAD']);
const expected = new Set(git(['cat-file', '--batch-check=%(objecttype) %(objectname)'], ids)
  .trimEnd().split('\n').filter(x => x.startsWith('blob ')).map(x => x.slice(5)));
const groups = {}, coldGets = [];
const rawChildren = new Set();
const unmatchedRaw = new Set();
let allocatedFileBytes = 0;
function read(group, id) {
  const hex = id.toString('hex');
  return readFileSync(join(root, group, hex.slice(0, 2), hex.slice(2)));
}
function walkIndex(id, hash, counts) {
  const node = read('blob-index', id);
  counts.gets++;
  if (node[5] === 1) {
    for (const at of [15, 56]) walkIndex(node.subarray(at, at + 32), hash, counts);
  } else {
    assert.equal(node[5], 0);
    for (let at = 6; at < node.length; at += 40) {
      const chunk = read('chunks', node.subarray(at + 8, at + 40));
      assert.equal(chunk.length, Number(node.readBigUInt64LE(at)));
      counts.gets++; counts.bytes += chunk.length; hash.update(chunk);
    }
  }
}
function visit(dir = '') {
  for (const e of readdirSync(join(root, dir), { withFileTypes: true })) {
    const p = join(dir, e.name);
    if (e.isDirectory()) { visit(p); continue; }
    assert(e.isFile());
    const group = p.split('/').slice(0, p.startsWith('content/') ? 2 : 1).join('/');
    const st = statSync(join(root, p));
    const g = groups[group] ??= { objects: 0, bytes: 0 }; g.objects++; g.bytes += st.size;
    allocatedFileBytes += st.blocks * 512;
    if (group !== 'content/blob') continue;
    const record = readFileSync(join(root, p)), size = Number(record.readBigUInt64LE(8));
    const id = p.split('/').slice(-2).join('');
    if (record[6] === 5 && createHash('sha256').update(record.subarray(16)).digest('hex') === id) continue; // interior index
    const hash = createHash('sha1').update(`blob ${size}\0`);
    const counts = { gets: 1, bytes: 0 };
    if (record[6] === 0) { hash.update(record.subarray(16)); counts.bytes = record.length - 16; }
    else if (record[6] === 5) {
      const walk = r => {
        if (r[6] === 0) { counts.bytes += r.length - 16; hash.update(r.subarray(16)); return; }
        assert.equal(r[6], 5);
        const n = r.subarray(16);
        const child = at => { counts.gets++; walk(read('content/blob', n.subarray(at, at+32))); };
        if (n[5] === 1) { child(15); child(56); }
        else { assert.equal(n[5], 0); for (let at=6; at<n.length; at+=40) { rawChildren.add(n.subarray(at+8,at+40).toString('hex')); child(at+8); } }
      };
      walk(record);
    } else { assert.equal(record[6], 4); walkIndex(record.subarray(25), hash, counts); }
    assert.equal(counts.bytes, size);
    if (record[6] === 0 && createHash('sha256').update(`blob ${size}\0`).update(record.subarray(16)).digest('hex') !== id) {
      unmatchedRaw.add(id); continue;
    }
    if (!expected.delete(hash.digest('hex'))) {
      assert.equal(record[6], 0); unmatchedRaw.add(id); continue;
    }
    coldGets.push(counts.gets);
  }
}
visit(); assert.equal(expected.size, 0); coldGets.sort((x, y) => x - y);
for (const id of unmatchedRaw) assert(rawChildren.has(id), `unreferenced raw child ${id}`);
console.log(JSON.stringify({ tip: git(['rev-parse', 'HEAD']).trim(), groups,
  bytes: Object.values(groups).reduce((a, g) => a + g.bytes, 0),
  objects: Object.values(groups).reduce((a, g) => a + g.objects, 0),
  allocatedFileBytes, verified: coldGets.length, medianUncachedFullReadObjects: coldGets[Math.ceil(coldGets.length / 2)-1] }));
