//! A Git-style copy/insert matcher, confined to the candidate parent leaves.
//! Index aligned seeds in the source and scan every offset in the target: an
//! insertion need not preserve alignment. No fingerprint is accepted as proof
//! of a match; the seed keys and both extensions compare actual bytes.
use super::*;

const SEED: usize = 16;
const PROBES: usize = 8;
const COPY_COST: usize = size_of::<composite::ArchivedCopySpan>();

#[derive(Clone, Copy, Debug)]
struct Run {
    dst: usize,
    src: usize, // offset in the concatenated parent window
    source: usize,
    len: usize,
}

// Sparse posting lists avoid a separate allocation per distinct seed. Keep
// the earliest occurrence as well as a bounded number of recent alternatives:
// the last seeds of a long repeated run may have very little suffix to copy.
struct Posting {
    at: usize,
    source: usize,
    previous: Option<usize>,
}

pub(super) fn multi_region(
    bytes: &[u8],
    old: &[u8],
    sources: &[(usize, Link)],
) -> Option<Composite> {
    if bytes.len() <= COPY_COST || old.len() <= COPY_COST {
        return None;
    }
    let seed_count = old.len() / SEED;
    let mut buckets: HashMap<&[u8], (usize, usize)> = HashMap::with_capacity(seed_count);
    let mut posts = Vec::with_capacity(seed_count);
    for (source, &(start, link)) in sources.iter().enumerate() {
        if link.depth >= composite::MAX_DEPTH {
            continue;
        }
        for (i, seed) in old[start..start + link.len as usize]
            .chunks_exact(SEED)
            .enumerate()
        {
            let n = posts.len();
            let entry = buckets.entry(seed).or_insert((n, n));
            posts.push(Posting {
                at: start + i * SEED,
                source,
                previous: (entry.1 != n).then_some(entry.1),
            });
            entry.1 = n;
        }
    }
    let mut runs = Vec::new();
    let mut pos = 0;
    let mut pending = 0; // start of as-yet uncopied literal bytes
    let mut last_src_end = 0;
    while pos + SEED <= bytes.len() {
        let seed = &bytes[pos..pos + SEED];
        let Some(&(first, last)) = buckets.get(seed) else {
            pos += 1;
            continue;
        };
        let predicted = last_src_end + (pos - pending);
        let mut best: Option<Run> = None;
        let mut probe = |at: usize, source: usize| {
            let (start, link) = sources[source];
            let end = start + link.len as usize;
            let back = old[start..at]
                .iter()
                .rev()
                .zip(bytes[pending..pos].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let forward = old[at + SEED..end]
                .iter()
                .zip(&bytes[pos + SEED..])
                .take_while(|(a, b)| a == b)
                .count();
            let run = Run {
                dst: pos - back,
                src: at - back,
                source,
                len: back + SEED + forward,
            };
            // Prefer continuing the old alignment on ties (especially useful
            // for blank lines and other repeated sequences).
            if run.len > COPY_COST
                && best.is_none_or(|b| {
                    run.len > b.len
                        || run.len == b.len
                            && at.abs_diff(predicted) < (b.src + pos - b.dst).abs_diff(predicted)
                })
            {
                best = Some(run);
            }
        };
        if let Some((source, _)) = sources.iter().enumerate().find(|(_, (start, link))| {
            link.depth < composite::MAX_DEPTH
                && predicted >= *start
                && predicted + SEED <= *start + link.len as usize
        }) && &old[predicted..predicted + SEED] == seed
        {
            probe(predicted, source);
        }
        probe(posts[first].at, posts[first].source);
        let mut next = Some(last);
        for _ in 1..PROBES {
            let Some(n) = next else { break };
            if n == first {
                break;
            }
            let p = &posts[n];
            probe(p.at, p.source);
            next = p.previous;
        }
        if let Some(run) = best {
            pos = run.dst + run.len;
            pending = pos;
            last_src_end = run.src + run.len;
            runs.push(run);
        } else {
            pos += 1;
        }
    }
    if runs.is_empty() {
        return None;
    }
    if runs.len() > composite::FANOUT {
        // Inline the least profitable runs rather than rejecting every patch
        // with more copy candidates than the reader can represent.
        runs.sort_unstable_by_key(|r| (std::cmp::Reverse(r.len), r.dst));
        runs.truncate(composite::FANOUT);
        runs.sort_unstable_by_key(|r| r.dst);
    }
    let copied: usize = runs.iter().map(|r| r.len).sum();
    let inserted = bytes.len() - copied;
    // Matches can be reordered or reuse a parent range more than once. Count
    // the union of source ranges, not total copied bytes, for deletion cost.
    let mut intervals = runs.clone();
    intervals.sort_unstable_by_key(|r| (r.source, r.src));
    let mut old_len = 0;
    let mut covered = 0;
    let mut end = 0;
    let mut source = None;
    for r in intervals {
        if source != Some(r.source) {
            source = Some(r.source);
            end = 0;
            old_len += sources[r.source].1.len as usize;
        }
        let stop = r.src + r.len;
        covered += stop.saturating_sub(end.max(r.src));
        end = end.max(stop);
    }
    if inserted.max(old_len - covered) * 100 > MAX_REWRITE_PERCENT * bytes.len().max(old_len) {
        return None;
    }
    let mut refs = Vec::with_capacity(runs.len());
    let mut literals = Vec::with_capacity(inserted);
    let mut end = 0;
    for r in runs {
        let (at, link) = sources[r.source];
        literals.extend_from_slice(&bytes[end..r.dst]);
        refs.push(CopySpan {
            source: link,
            start: (r.src - at) as u64,
            len: r.len as u64,
            before: (r.dst - end) as u32,
        });
        end = r.dst + r.len;
    }
    literals.extend_from_slice(&bytes[end..]);
    Some(Composite { refs, literals })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(len: usize) -> (Vec<u8>, [(usize, Link); 1]) {
        let bytes: Vec<_> = (0..len)
            .scan(7919u32, |v, _| {
                *v ^= *v << 13;
                *v ^= *v >> 17;
                *v ^= *v << 5;
                Some(*v as u8)
            })
            .collect();
        let link = Link {
            id: composite::id(&bytes),
            len: len as u64,
            depth: 0,
            height: 0,
        };
        (bytes, [(0, link)])
    }

    #[test]
    fn repeated_copies_do_not_hide_removed_bytes() {
        let (old, links) = source(4096);
        // Every new byte can be copied, but 75% of the parent was removed.
        assert!(multi_region(&old[..1024].repeat(4), &old, &links).is_none());
    }

    #[test]
    fn excess_runs_are_inlined_and_still_round_trip() {
        let (old, links) = source(70 * 512);
        let mut new = old.clone();
        for i in (511..new.len()).step_by(512) {
            new[i] ^= 0xff;
        }
        let delta = multi_region(&new, &old, &links).unwrap();
        assert_eq!(delta.refs.len(), composite::FANOUT);
        let mut resolved = vec![];
        let mut used = 0;
        for r in delta.refs {
            let end = used + r.before as usize;
            resolved.extend_from_slice(&delta.literals[used..end]);
            used = end;
            resolved.extend_from_slice(&old[r.start as usize..(r.start + r.len) as usize]);
        }
        resolved.extend_from_slice(&delta.literals[used..]);
        assert_eq!(resolved, new);
    }
}
