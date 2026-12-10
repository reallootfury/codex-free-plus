//! Repeated short adaptive admissions, using the same production module.
#[path="../src/resource_pressure.rs"]
#[allow(dead_code)]
mod resource_pressure;
fn main(){
    let mut total=0usize;
    for _ in 0..20_000 {
        let n=resource_pressure::recommended(std::hint::black_box(8),true);
        assert!((1..=8).contains(&n));
        total+=n;
    }
    std::hint::black_box(total);
}
