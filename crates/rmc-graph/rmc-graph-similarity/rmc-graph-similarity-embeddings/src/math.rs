/// Cosine similarity between two equal-length f32 vectors.
///
/// Returns 0.0 when either vector has zero norm instead of NaN. Slices of
/// unequal length are silently truncated to the shorter length via `zip`.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let mut dot = 0f32;
    let mut na = 0f32;
    let mut nb = 0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

#[cfg(test)]
#[path = "../tests/math_tests.rs"]
mod tests;
