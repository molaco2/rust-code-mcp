use std::collections::HashMap;
use std::hash::Hash;

#[derive(Debug, Clone)]
pub struct Ranked<K, P> {
    pub key: K,
    pub raw_score: f32,
    pub payload: P,
}

#[derive(Debug, Clone)]
pub struct Fused<K, P> {
    pub key: K,
    pub score: f32,
    pub payload: P,
    pub rank_a: Option<usize>,
    pub rank_b: Option<usize>,
    pub score_a: Option<f32>,
    pub score_b: Option<f32>,
}

struct FusedAccumulator<K, P> {
    key: K,
    score: f32,
    payload: Option<P>,
    rank_a: Option<usize>,
    rank_b: Option<usize>,
    score_a: Option<f32>,
    score_b: Option<f32>,
}

fn rank_ord(rank: Option<usize>) -> usize {
    rank.unwrap_or(usize::MAX)
}

/// Reciprocal rank fusion of two legs: each item gets `weight / (k + rank)` from each leg that
/// has it. The rank is the one-based input position, so each leg must be in rank order, best
/// first; `raw_score` is only carried through. A key that shows again later in a leg is ignored.
pub fn rrf_fuse<K, P, M>(
    a: Vec<Ranked<K, P>>,
    b: Vec<Ranked<K, P>>,
    k: f32,
    weight_a: f32,
    weight_b: f32,
    merge_payload: M,
) -> Vec<Fused<K, P>>
where
    K: Eq + Hash + Copy,
    M: Fn(P, P) -> P,
{
    let mut by_key = HashMap::new();
    let mut fused: Vec<FusedAccumulator<K, P>> = Vec::new();

    for (rank, item) in a.into_iter().enumerate() {
        let rank = rank + 1;
        let contribution = weight_a / (k + rank as f32);
        match by_key.get(&item.key).copied() {
            Some(idx) => {
                let slot: &mut FusedAccumulator<K, P> = &mut fused[idx];
                if slot.rank_a.is_none() {
                    slot.score += contribution;
                    slot.rank_a = Some(rank);
                    slot.score_a = Some(item.raw_score);
                    slot.payload = match slot.payload.take() {
                        Some(payload) => Some(merge_payload(payload, item.payload)),
                        None => Some(item.payload),
                    };
                }
            }
            None => {
                by_key.insert(item.key, fused.len());
                fused.push(FusedAccumulator {
                    key: item.key,
                    score: contribution,
                    payload: Some(item.payload),
                    rank_a: Some(rank),
                    rank_b: None,
                    score_a: Some(item.raw_score),
                    score_b: None,
                });
            }
        }
    }

    for (rank, item) in b.into_iter().enumerate() {
        let rank = rank + 1;
        let contribution = weight_b / (k + rank as f32);
        match by_key.get(&item.key).copied() {
            Some(idx) => {
                let slot: &mut FusedAccumulator<K, P> = &mut fused[idx];
                if slot.rank_b.is_none() {
                    slot.score += contribution;
                    slot.rank_b = Some(rank);
                    slot.score_b = Some(item.raw_score);
                    slot.payload = match slot.payload.take() {
                        Some(payload) => Some(merge_payload(payload, item.payload)),
                        None => Some(item.payload),
                    };
                }
            }
            None => {
                by_key.insert(item.key, fused.len());
                fused.push(FusedAccumulator {
                    key: item.key,
                    score: contribution,
                    payload: Some(item.payload),
                    rank_a: None,
                    rank_b: Some(rank),
                    score_a: None,
                    score_b: Some(item.raw_score),
                });
            }
        }
    }

    let mut fused = fused
        .into_iter()
        .map(|entry| Fused {
            key: entry.key,
            score: entry.score,
            payload: entry.payload.unwrap(),
            rank_a: entry.rank_a,
            rank_b: entry.rank_b,
            score_a: entry.score_a,
            score_b: entry.score_b,
        })
        .collect::<Vec<_>>();

    fused.sort_by(|a, b| {
        b.score.total_cmp(&a.score).then_with(|| {
            rank_ord(a.rank_a)
                .cmp(&rank_ord(b.rank_a))
                .then_with(|| rank_ord(a.rank_b).cmp(&rank_ord(b.rank_b)))
        })
    });

    fused
}

#[cfg(test)]
#[path = "../tests/fusion_tests.rs"]
mod tests;
