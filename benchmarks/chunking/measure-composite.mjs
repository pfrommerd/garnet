// Independent reader for the GNCB v1 rkyv wire layout (LE, 32-bit relative
// pointers). node measure-composite.mjs <fresh local store> <single-tip.git>
import {readdirSync, readFileSync, statSync} from 'node:fs';
import {join} from 'node:path';
import {createHash} from 'node:crypto';
import {execFileSync} from 'node:child_process';
import assert from 'node:assert/strict';
const [root,repo]=process.argv.slice(2);
const git=(args,input)=>execFileSync('git',['-C',repo,...args],{input,encoding:'utf8'});
const expected=new Set(git(['cat-file','--batch-check=%(objecttype) %(objectname)'],git(['rev-list','--objects','--no-object-names','HEAD'])).trimEnd().split('\n').filter(s=>s.startsWith('blob ')).map(s=>s.slice(5)));
const nodes=new Map(), groups={}; let total=0,objects=0,allocated=0,patched=0;
function visit(dir='') {for(const e of readdirSync(join(root,dir),{withFileTypes:true})) {
  const path=join(dir,e.name);if(e.isDirectory()){visit(path);continue;}
  const st=statSync(join(root,path));total+=st.size;allocated+=512*st.blocks;objects++;
  const group=path.split('/').slice(0,path.startsWith('content/')?2:1).join('/');groups[group]=(groups[group]??0)+st.size;
  if(group!=='content/blob')continue;
  const b=readFileSync(join(root,path));assert.equal(b[6],6);assert.equal(b.toString('ascii',16,20),'GNCB');
  const id=path.split('/').slice(-2).join(''),length=Number(b.readBigUInt64LE(8)),vec=b.length-16;
  const count=b.readUInt32LE(vec+4),spans=vec+b.readInt32LE(vec);let lit=vec+8+b.readInt32LE(vec+8);const end=lit+b.readUInt32LE(vec+12);
  const parts=[];let depth=0,index=count>0 && lit===end;
  for(let i=0;i<count;i++) {const p=spans+72*i,source=b.subarray(p,p+32).toString('hex'),size=Number(b.readBigUInt64LE(p+32)),start=Number(b.readBigUInt64LE(p+48)),len=Number(b.readBigUInt64LE(p+56)),before=b.readUInt32LE(p+64);
    if(before){parts.push({data:b.subarray(lit,lit+before),len:before});lit+=before;}
    assert(start+len<=size);parts.push({source,start,len,size,depth:b[p+40]});depth=Math.max(depth,b[p+40]);index&&=start===0&&len===size;
  }
  assert(lit<=end);if(lit<end)parts.push({data:b.subarray(lit,end),len:end-lit});assert.equal(parts.reduce((s,p)=>s+p.len,0),length);
  if(count&&!index){depth++;patched++;}assert(depth<=8);nodes.set(id,{parts,length,depth});
}}
visit();
function resolve(id,from,to,out){const n=nodes.get(id);out.visits++;out.seen.add(id);assert(to<=n.length);let at=0;
  for(const p of n.parts){const lo=Math.max(from,at)-at,hi=Math.min(to,at+p.len)-at;if(lo<hi){if(p.source){const child=nodes.get(p.source);assert.equal(child.length,p.size);assert.equal(child.depth,p.depth);resolve(p.source,p.start+lo,p.start+hi,out);}else out.parts.push(p.data.subarray(lo,hi));}at+=p.len;}
}
const full=[],mid=[],uniqueFull=[],uniqueMid=[];let maxDepth=0;
for(const [id,n] of nodes){const out={visits:0,parts:[],seen:new Set()};resolve(id,0,n.length,out);const bytes=Buffer.concat(out.parts);assert.equal(bytes.length,n.length);
  const framed=Buffer.concat([Buffer.from('Garnet:resolved-blob:1\0'),bytes]);
  assert.equal(execFileSync('b3sum',['--no-names'],{input:framed,encoding:'utf8'}).trim(),id);
  maxDepth=Math.max(maxDepth,n.depth);if(!expected.delete(createHash('sha1').update(`blob ${n.length}\0`).update(bytes).digest('hex')))continue;
  full.push(out.visits);uniqueFull.push(out.seen.size);const r={visits:0,parts:[],seen:new Set()},start=Math.max(0,Math.floor((n.length-500)/2)),end=Math.min(n.length,start+500);resolve(id,start,end,r);assert(Buffer.concat(r.parts).equals(bytes.subarray(start,end)));mid.push(r.visits);uniqueMid.push(r.seen.size);
}
assert.equal(expected.size,0);const median=a=>a.sort((a,b)=>a-b)[Math.ceil(a.length/2)-1];
console.log(JSON.stringify({tip:git(['rev-parse','HEAD']).trim(),bytes:total,objects,allocatedFileBytes:allocated,groups,verifiedFiles:full.length,verifiedComposites:nodes.size,patchedLeaves:patched,maxDepth,medianUncachedFullReadObjects:median(full),medianUncachedMiddle500ReadObjects:median(mid),medianDistinctFullReadObjects:median(uniqueFull),medianDistinctMiddle500ReadObjects:median(uniqueMid)},null,2));
