use super::cosine;

#[test]
fn cosine_basic_identities() {
    // identical -> 1.0
    let v = vec![1.0_f32, 2.0, 3.0];
    assert!((cosine(&v, &v) - 1.0).abs() < 1e-6);
    // orthogonal -> 0.0
    let a = vec![1.0_f32, 0.0];
    let b = vec![0.0_f32, 1.0];
    assert!(cosine(&a, &b).abs() < 1e-6);
    // opposite -> -1.0
    let a = vec![1.0_f32, 2.0, 3.0];
    let neg: Vec<f32> = a.iter().map(|x| -x).collect();
    assert!((cosine(&a, &neg) + 1.0).abs() < 1e-6);
    // zero-norm input -> 0.0 (no NaN)
    let z = vec![0.0_f32; 3];
    assert_eq!(cosine(&z, &v), 0.0);
    assert_eq!(cosine(&v, &z), 0.0);
}
