// GN=<benchmark gn> node sweep.mjs <prefix.git> <full.git> <ssh key> <output dir>
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
const [prefix, full, key, out] = process.argv.slice(2);
const runner = fileURLToPath(new URL('import.sh', import.meta.url));
fs.mkdirSync(out, { recursive: true });
function run(stage, p) {
  const [alg, avg, raw, tier, leaf] = p, name = `${stage}-${p.join('-')}`;
  const env = { ...process.env, MEASURE: 'measure.mjs', BENCH_AVG: String(avg), BENCH_RAW: String(raw), BENCH_TIER: String(tier), BENCH_LEAF: String(leaf) };
  delete env.BENCH_BUZ;
  if (alg === 'buz') env.BENCH_BUZ = '1';
  const json = execFileSync('bash', [runner, path.join(out, name), stage === 'prefix' ? prefix : full, key], { env, stdio: ['ignore','pipe','inherit'] });
  fs.writeFileSync(path.join(out, name + '.json'), json);
  return { p, ...JSON.parse(json) };
}
const baseline = ['fast', 32768, 65520, 65520, 64];
const profiles = [baseline, ['buz', 128, 984, 1048576, 64]];
for (const alg of ['fast', 'buz']) {
  for (const avg of [256,512,1024,2048]) profiles.push([alg,avg,984,65536,64]);
  for (const avg of [256,512,1024]) profiles.push([alg,avg,984,1048576,64]);
  for (const leaf of [8,16]) for (const avg of [256,512]) profiles.push([alg,avg,984,1048576,leaf]);
  profiles.push([alg,256,984,262144,64]);
  for (const raw of [256,2048]) profiles.push([alg,512,raw,1048576,64]);
}
const ranked = profiles.map(p => run('prefix', p)).sort((a,b) => a.bytes-b.bytes);
const finalists = new Set([baseline, ...ranked.slice(0, 3).map(r => r.p)]);
for (const select of [p=>p[0]==='fast',p=>p[0]==='buz',p=>p[3]===65536,p=>p[4]<64]) finalists.add(ranked.find(r=>select(r.p)).p);
// Controls for medium-size chunks and an intermediate tier cutoff.
for (const name of ['fast-256-984-262144-64', 'buz-512-984-1048576-8', 'fast-512-984-1048576-16']) finalists.add(ranked.find(r => r.p.join('-') === name).p);
// Follow-up: isolate the 1 KiB target and the cost of narrower index leaves.
for (const alg of ['fast', 'buz']) for (const leaf of [16,64]) {
  if (![...finalists].some(p => p.join('-') === `${alg}-1024-984-1048576-${leaf}`)) finalists.add([alg,1024,984,1048576,leaf]);
}
for (const p of finalists) run('full', p);
