//! Concurrent admission probes, exercising production sample cache.
#[path="../src/resource_pressure.rs"]
#[allow(dead_code)]
mod resource_pressure;
fn main(){
    let workers=8;
    let barrier=std::sync::Barrier::new(workers);
    std::thread::scope(|scope|{
        for _ in 0..workers {
            let barrier=&barrier;
            scope.spawn(move||{
                barrier.wait();
                for _ in 0..100_000 {
                    let n=resource_pressure::recommended(std::hint::black_box(8),true);
                    assert!((1..=8).contains(&n));std::hint::black_box(n);
                }
            });
        }
    });
}
