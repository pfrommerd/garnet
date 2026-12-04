// Re-encode the pinned, single-pack SHA-1 bare repository without DEFLATE
// compression. Preserve its packing order, object representations and delta
// bases. The input is read-only. Usage: node git-uncompressed.mjs repo.git tmpdir
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {cpSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync} from 'node:fs';
import {join, resolve} from 'node:path';
import {deflateSync, inflateSync} from 'node:zlib';

const [source, tmp] = process.argv.slice(2).map(p => resolve(p));
const scratch = mkdtempSync(join(tmp, 'git-level0-'));
const git = (repo, args, input) => execFileSync('git', ['-C', repo, ...args], {encoding:'utf8', input, maxBuffer:16 * 1024 * 1024});
function size(dir) {
  return readdirSync(dir, {withFileTypes:true}).reduce((n,e) => n + (e.isDirectory() ? size(join(dir,e.name)) : statSync(join(dir,e.name)).size), 0);
}
// Git's negative-distance encoding uses a biased, big-endian base-128 varint.
function encodeDistance(n) {
  assert(n>0);
  const bytes=[n%128];
  while ((n=Math.floor(n/128))>0) { n--; bytes.push(128+n%128); }
  return Buffer.from(bytes.reverse());
}
try {
  assert.equal(git(source,['rev-parse','--show-object-format']).trim(),'sha1');
  const repo = join(scratch, 'copy.git'); cpSync(source,repo,{recursive:true});
  const dir=join(repo,'objects','pack');
  const packs=readdirSync(dir).filter(f=>f.endsWith('.pack'));assert.equal(packs.length,1);
  const stem=packs[0].slice(0,-5), packed=readFileSync(join(dir,packs[0]));
  const rows=git(repo,['verify-pack','-v',join(dir,stem+'.idx')]).split('\n').filter(l=>/^[0-9a-f]{40} /.test(l)).map(l=>l.trim().split(/\s+/)).sort((a,b)=>Number(a[4])-Number(b[4]));
  assert.equal(rows.length,packed.readUInt32BE(8));
  const chunks=[packed.subarray(0,12)], offsets=new Map(), inflated={}; let at=12;
  for (const [,kind,rawLength,recordLength,offset] of rows) {
    const start=Number(offset), end=start+Number(recordLength), type=(packed[start]>>4)&7;
    let p=start;while(packed[p++]&128) { /* skip type/size header */ }
    const hdr=packed.subarray(start,p);offsets.set(start,at);chunks.push(hdr);at+=hdr.length;
    if(type===6) {
      let b=packed[p++], distance=b&127;
      while(b&128) { b=packed[p++]; distance=(distance+1)*128+(b&127); }
      const newBase=offsets.get(start-distance);assert.notEqual(newBase,undefined);
      const ref=encodeDistance(offsets.get(start)-newBase);chunks.push(ref);at+=ref.length;
    } else if(type===7) {chunks.push(packed.subarray(p,p+20));p+=20;at+=20;}
    const bytes=inflateSync(packed.subarray(p,end));assert.equal(bytes.length,Number(rawLength));
    inflated[kind]=(inflated[kind]??0)+bytes.length;
    const frame=deflateSync(bytes,{level:0});chunks.push(frame);at+=frame.length;
  }
  const body=Buffer.concat(chunks);assert.equal(body.length,at);
  const hash=createHash('sha1').update(body).digest(), name=`pack-${hash.toString('hex')}.pack`;
  writeFileSync(join(dir,name),Buffer.concat([body,hash]));
  for(const ext of ['.pack','.idx','.rev'])rmSync(join(dir,stem+ext),{force:true});
  git(repo,['index-pack','--rev-index',join(dir,name)]);git(repo,['fsck','--full','--no-dangling']);
  const resolved={};
  for(const line of git(repo,['cat-file','--batch-check=%(objecttype) %(objectsize)'],rows.map(r=>r[0]).join('\n')+'\n').trim().split('\n')) {
    const [type,n]=line.split(' ');resolved[type]=(resolved[type]??0)+Number(n);
  }
  console.log(JSON.stringify({objectCount:rows.length,gitBareBytes:size(source),gitBareLevel0Bytes:size(repo),originalPackBytes:packed.length,level0PackBytes:body.length+20,inflatedPackPayloadBytes:inflated,fullyResolvedObjectBytes:resolved},null,2));
} finally { rmSync(scratch,{recursive:true,force:true}); }
