//! Conservative per-request parallelism adjustment; the shared semaphore
//! remains the absolute worker cap. Missing OS metrics fall back to normal.
fn cap(requested: usize, cores: usize, load: Option<f64>, pressure: Option<u8>) -> usize {
    let mut n = requested.max(1).min(cores.max(1));
    if load.is_some_and(|v| v.is_finite() && v > cores as f64) {
        n = n.div_ceil(2)
    }
    match pressure {
        Some(2) => n.div_ceil(2),
        Some(4) => 1,
        _ => n,
    }
}
#[cfg(unix)]
fn load() -> Option<f64> {
    let mut value = 0.0;
    (unsafe { libc::getloadavg(&mut value, 1) } == 1).then_some(value)
}
#[cfg(not(unix))]
fn load() -> Option<f64> {
    None
}
#[cfg(target_os = "macos")]
fn pressure() -> Option<u8> {
    let mut value: libc::c_int = 0;
    let mut length = std::mem::size_of_val(&value);
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&mut value as *mut libc::c_int).cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && length == std::mem::size_of_val(&value))
        .then(|| u8::try_from(value).ok())
        .flatten()
        .filter(|v| matches!(v, 1 | 2 | 4))
}
#[cfg(target_os = "linux")]
fn pressure() -> Option<u8> {
    let data = std::fs::read_to_string("/proc/meminfo").ok()?;
    let read = |key: &str| {
        data.lines().find_map(|line| {
            line.strip_prefix(key)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    let total = read("MemTotal:")?;
    let available = read("MemAvailable:")?;
    classify_available(total,available)
}
#[cfg(any(target_os="linux",windows,test))]
fn classify_available(total:u64,available:u64)->Option<u8>{
    if total == 0 || available>total {return None;}
    let pct = (u128::from(available)*100)/u128::from(total);
    Some(if pct < 5 {
        4
    } else if pct < 15 {
        2
    } else {
        1
    })
}
#[cfg(windows)]
fn pressure()->Option<u8>{
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx,MEMORYSTATUSEX};
    // SAFETY: the API receives a correctly sized writable POD structure.
    let mut info:MEMORYSTATUSEX=unsafe{std::mem::zeroed()};
    info.dwLength=std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe{GlobalMemoryStatusEx(&mut info)}==0{return None;}
    classify_available(info.ullTotalPhys,info.ullAvailPhys)
}
#[cfg(not(any(target_os = "macos", target_os = "linux",windows)))]
fn pressure() -> Option<u8> {
    None
}
// Amortize OS probes over bursts of small requests, never across more than
// 100 ms. Thread-local copies preserve the original timestamp and avoid
// mutex contention on warm admissions. One lock coalesces expired samples.
use std::cell::Cell;
use std::sync::Mutex;
use std::time::{Duration, Instant};
const SAMPLE_TTL: Duration = Duration::from_millis(100);
#[derive(Clone, Copy)]
struct Sample { cores: usize, load: Option<f64>, pressure: Option<u8> }
#[derive(Default)]
struct SampleCache(Option<(Instant, Sample)>);
impl SampleCache {
    fn get(&mut self, now: Instant, refresh: impl FnOnce()->Sample) -> Sample {
        if let Some((at, sample))=self.0 && now.saturating_duration_since(at)<SAMPLE_TTL {
            return sample;
        }
        let sample=refresh();
        self.0=Some((now,sample));
        sample
    }
}
static SAMPLE: Mutex<SampleCache> = Mutex::new(SampleCache(None));
thread_local!{static LOCAL_SAMPLE:Cell<Option<(Instant,Sample)>>=const{Cell::new(None)};}
fn cores()->usize { std::thread::available_parallelism().map(|n|n.get()).unwrap_or(4) }
fn sample()->Sample {
    LOCAL_SAMPLE.with(|local|{
        let now=Instant::now();
        if let Some((at,sample))=local.get() && now.saturating_duration_since(at)<SAMPLE_TTL{return sample;}
        let mut cache=SAMPLE.lock().unwrap_or_else(|e|e.into_inner());
        let result=cache.get(Instant::now(),||Sample{cores:cores(),load:load(),pressure:pressure()});
        // Never timestamp a cached global value again: that would extend
        // the maximum age of a pressure reading by another full TTL.
        local.set(cache.0);
        result
    })
}
fn cache_limit(requested:usize, pressure:Option<u8>)->usize {
    match pressure {Some(4)=>0,Some(2)=>requested/2,_=>requested}
}
pub(crate) fn critical()->bool {sample().pressure==Some(4)}
pub fn recommended(requested: usize, enabled: bool) -> usize {
    if !enabled { return requested.max(1).min(cores()); }
    let s=sample();
    cap(requested,s.cores,s.load,s.pressure)
}
pub(crate) fn recommended_with_cache(requested:usize, capacity:usize, enabled:bool)->(usize,usize) {
    if !enabled {return (requested.max(1).min(cores()),capacity);}
    let s=sample();
    (cap(requested,s.cores,s.load,s.pressure),cache_limit(capacity,s.pressure))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_memory_pressure_boundaries(){
        assert_eq!(classify_available(0,0),None);
        assert_eq!(classify_available(100,101),None);
        assert_eq!(classify_available(100,4),Some(4));
        assert_eq!(classify_available(100,5),Some(2));
        assert_eq!(classify_available(100,14),Some(2));
        assert_eq!(classify_available(100,15),Some(1));
        assert_eq!(classify_available(u64::MAX,u64::MAX),Some(1));
    }
    #[test]
    fn local_cache_uses_original_global_timestamp(){
        let now=Instant::now();
        let old=now.checked_sub(SAMPLE_TTL+Duration::from_millis(1)).unwrap();
        LOCAL_SAMPLE.with(|cell|cell.set(Some((old,Sample{cores:usize::MAX,load:None,pressure:None}))));
        let s=sample();assert_ne!(s.cores,usize::MAX);
        let local=LOCAL_SAMPLE.with(|cell|cell.get().unwrap());
        let shared=SAMPLE.lock().unwrap_or_else(|e|e.into_inner()).0.unwrap();
        // Another test thread may refresh, but the local stamp can never be newer.
        assert!(local.0<=shared.0);
    }
    #[test]
    fn pressure_and_load_reduce_but_never_disable_workers() {
        assert_eq!(cap(8, 12, Some(2.0), Some(1)), 8);
        assert_eq!(cap(8, 12, Some(13.0), Some(1)), 4);
        assert_eq!(cap(8, 12, Some(2.0), Some(2)), 4);
        assert_eq!(cap(8, 12, Some(13.0), Some(2)), 2);
        assert_eq!(cap(8, 12, None, Some(4)), 1);
        assert_eq!(cap(8, 2, None, None), 2);
        assert_eq!(cap(0, 0, None, None), 1);
    }
    #[test]
    fn cached_samples_expire_and_cache_budget_never_grows() {
        let start=Instant::now();
        let mut cache=SampleCache::default();
        let original=cache.get(start,||Sample{cores:8,load:None,pressure:Some(1)});
        assert_eq!(original.pressure,Some(1));
        assert_eq!(cache.get(start+Duration::from_millis(99),||panic!("unexpected probe")).pressure,Some(1));
        let critical=cache.get(start+SAMPLE_TTL,||Sample{cores:4,load:None,pressure:Some(4)});
        assert_eq!(cap(8,critical.cores,critical.load,critical.pressure),1);
        assert_eq!(cache_limit(1024,critical.pressure),0);
        assert_eq!(cache_limit(1024,Some(2)),512);
        assert_eq!(cache_limit(0,Some(2)),0);
        assert_eq!(cache_limit(1024,None),1024);
    }
}
