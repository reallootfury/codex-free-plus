//! Platform asynchronous byte reads. The operation owns its allocation and
//! scheduler admission even if the request is cancelled or dropped.
use crate::types::ScanPermit;
use std::{fs::File, io, path::Path};
#[cfg(any(target_os="macos",windows))]
use std::ffi::c_void;
use tokio::sync::oneshot;

type Completion = io::Result<(Vec<u8>, ScanPermit)>;
#[cfg(all(test,target_os="linux"))]
pub(super) fn unavailable_may_skip(message:&str)->bool{
    message.contains("io_uring unavailable")&&std::env::var_os("CODEX_FREE_REQUIRE_NATIVE_IO").is_none()
}
#[cfg(any(target_os="macos",windows))]
struct Pending {
    bytes: Vec<u8>,
    permit: ScanPermit,
    sender: oneshot::Sender<Completion>,
}
#[cfg(target_os="macos")]
unsafe extern "C" {
    fn cf_dispatch_read(fd: libc::c_int, buffer: *mut u8, length: usize,
        context: *mut c_void, complete: unsafe extern "C" fn(*mut c_void, usize, libc::c_int));
}
#[cfg(target_os="macos")]
unsafe extern "C" fn complete(context: *mut c_void, size: usize, error: i32) {
    // SAFETY: the C shim calls this exactly once, after its final buffer
    // access and descriptor close. No Rust reference aliases the allocation.
    finish(*unsafe { Box::from_raw(context.cast::<Pending>()) },size,error);
}
#[cfg(any(target_os="macos",windows))]
fn finish(Pending{mut bytes,permit,sender}:Pending,size:usize,error:i32){
    let result = if error != 0 { Err(io::Error::from_raw_os_error(error)) }
        else if size > bytes.len() { Err(io::Error::other("Native read exceeded buffer")) }
        else { bytes.truncate(size); Ok((bytes,permit)) };
    let _ = sender.send(result);
}

pub(super) fn open(path:&Path)->io::Result<File>{
    let mut options=std::fs::OpenOptions::new();options.read(true);
    #[cfg(unix)]
    {use std::os::unix::fs::OpenOptionsExt;options.custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK);}
    #[cfg(windows)]
    {use std::os::windows::fs::OpenOptionsExt;use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED,FILE_FLAG_OPEN_REPARSE_POINT};options.custom_flags(FILE_FLAG_OVERLAPPED|FILE_FLAG_OPEN_REPARSE_POINT);}
    let file=options.open(path)?;let meta=file.metadata()?;
    if !meta.is_file(){return Err(io::Error::other("Native read requires a regular file"));}
    #[cfg(windows)]
    {use std::os::windows::fs::MetadataExt;use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;if meta.file_attributes()&FILE_ATTRIBUTE_REPARSE_POINT!=0{return Err(io::Error::other("Native read rejects reparse points"));}}
    Ok(file)
}

pub(super) fn submit(file: File, offset:u64,length: usize, permit: ScanPermit) -> io::Result<oneshot::Receiver<Completion>> {
    let (sender,receiver)=oneshot::channel();
    if length==0 { let _=sender.send(Ok((Vec::new(),permit))); return Ok(receiver); }
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(length).map_err(|_|io::Error::other("Cannot allocate byte window"))?;
    bytes.resize(length,0);
    #[cfg(target_os="linux")]
    { linux::enqueue(file,offset,length,bytes,permit,sender)?; }
    #[cfg(target_os="macos")]
    {
    let file={use std::io::{Seek,SeekFrom};let mut f=file;f.seek(SeekFrom::Start(offset))?;f};
    let mut pending=Box::new(Pending{bytes,permit,sender});
    let ptr=pending.bytes.as_mut_ptr();
    let context=Box::into_raw(pending).cast();
    // SAFETY: ownership of fd and the Box is transferred to the one-shot C
    // callback. The initialized Vec cannot move/reallocate before completion.
    {use std::os::fd::IntoRawFd;unsafe { cf_dispatch_read(file.into_raw_fd(),ptr,length,context,complete); }}
    }
    #[cfg(windows)]
    windows_backend::submit(file,offset,length,Pending{bytes,permit,sender})?;
    Ok(receiver)
}

#[cfg(windows)]
mod windows_backend {
    use super::*;
    use std::{cell::UnsafeCell,os::windows::io::AsRawHandle,sync::atomic::{AtomicUsize,Ordering}};
    use windows_sys::Win32::{Foundation::{GetLastError,ERROR_HANDLE_EOF,ERROR_IO_PENDING},Storage::FileSystem::ReadFile,
        System::{IO::{OVERLAPPED,OVERLAPPED_0,OVERLAPPED_0_0},Threading::{CreateThreadpoolIo,StartThreadpoolIo,CancelThreadpoolIo,CloseThreadpoolIo,PTP_IO,PTP_CALLBACK_INSTANCE}}};
    struct Operation {
        overlapped:UnsafeCell<OVERLAPPED>,
        file:File,
        io:PTP_IO,
        pending:Pending,
        owners:AtomicUsize,
        result:UnsafeCell<(usize,u32)>,
    }
    // Two owners: the issuing call and the one completion notification. The
    // completion owner records the result then releases. The last owner
    // reclaims the allocation. This also covers completion before ReadFile
    // returns, and immediate errors for which no callback will run.
    unsafe fn release(op:*mut Operation){
        // SAFETY: each caller owns one of the two references. AcqRel orders
        // completion writes before the last owner's exclusive reclamation.
        if unsafe{(*op).owners.fetch_sub(1,Ordering::AcqRel)}!=1{return;}
        let Operation{file,io,pending,result,..}=*unsafe{Box::from_raw(op)};
        drop(file);
        // All submitted I/O has completed. Windows defers destruction of
        // the TP_IO object while its callback is still returning.
        unsafe{CloseThreadpoolIo(io)};
        let (size,error)=result.into_inner();
        if error==ERROR_HANDLE_EOF{finish(pending,0,0);}else{finish(pending,size,error as i32);}
    }
    unsafe extern "system" fn completed(_:PTP_CALLBACK_INSTANCE,context:*mut c_void,_:*mut c_void,error:u32,size:usize,_:PTP_IO){
        let op=context.cast::<Operation>();
        // SAFETY: only the completion owner writes result, and it owns a
        // reference until release. The issuer never accesses this field.
        unsafe{*(*op).result.get()=(size,error);release(op);}
    }
    pub(super) fn submit(file:File,offset:u64,length:usize,mut pending:Pending)->io::Result<()> {
        let length=u32::try_from(length).map_err(|_|io::Error::other("Native byte window exceeds DWORD"))?;
        let handle=file.as_raw_handle();
        let buffer=pending.bytes.as_mut_ptr();
        let op=Box::into_raw(Box::new(Operation{overlapped:UnsafeCell::new(OVERLAPPED{
            Internal:0,InternalHigh:0,Anonymous:OVERLAPPED_0{Anonymous:OVERLAPPED_0_0{Offset:offset as u32,OffsetHigh:(offset>>32) as u32}},hEvent:std::ptr::null_mut()}),
            file,io:0,pending,owners:AtomicUsize::new(2),result:UnsafeCell::new((0,0))}));
        // SAFETY: handle is freshly opened with FILE_FLAG_OVERLAPPED, no
        // skip-on-success notification mode. All pointers remain stable until
        // both issuer and completion release. On immediate failure the
        // notification is cancelled and issuer consumes the callback owner.
        unsafe {
            let io=CreateThreadpoolIo(handle,Some(completed),op.cast(),std::ptr::null());
            if io==0{let error=io::Error::last_os_error();drop(Box::from_raw(op));return Err(error);}
            (*op).io=io;
            StartThreadpoolIo(io);
            if ReadFile(handle,buffer,length,std::ptr::null_mut(),(*op).overlapped.get())==0 {
                let error=GetLastError();
                if error!=ERROR_IO_PENDING {
                    CancelThreadpoolIo(io);
                    *(*op).result.get()=(0,error);
                    release(op);
                }
            }
            release(op);
        }
        Ok(())
    }
}

#[cfg(target_os="linux")]
mod linux {
    use super::*;
    use std::sync::OnceLock;
    use tokio::sync::mpsc;
    use tokio_uring::buf::BoundedBuf;
    struct Job {file:File,offset:u64,length:usize,bytes:Vec<u8>,permit:ScanPermit,sender:oneshot::Sender<Completion>}
    static SERVICE:OnceLock<Result<mpsc::Sender<Job>,String>>=OnceLock::new();
    async fn read(job:Job){
        let Job{file,offset,length,mut bytes,permit,sender}=job;
        let file=tokio_uring::fs::File::from_std(file);
        let result=async{
            let mut filled=0;
            while filled<length {
                let (result,buf)=file.read_at(bytes.slice(filled..length),offset+filled as u64).await;
                bytes=buf.into_inner();
                match result{Ok(0)=>break,Ok(n)=>filled+=n,Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,Err(e)=>return Err(e)}
            }
            bytes.truncate(filled);Ok(bytes)
        }.await;
        // The permit survives even a dropped receiver until the read and
        // asynchronous close complete. tokio-uring owns buffers while in flight.
        let _=file.close().await;
        let _=sender.send(result.map(|bytes|(bytes,permit)));
    }
    fn service()->Result<mpsc::Sender<Job>,String>{
        let (tx,mut rx)=mpsc::channel::<Job>(16);
        let (ready,wait)=std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new().name("codex-free-uring".into()).spawn(move||{
            let runtime=match tokio_uring::Runtime::new(&tokio_uring::builder()){Ok(rt)=>rt,Err(e)=>{let _=ready.send(Err(format!("io_uring unavailable: {e}")));return;}};
            if ready.send(Ok(())).is_err(){return;}
            runtime.block_on(async move{
                let mut tasks=tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        job=rx.recv(),if tasks.len()<16=>match job{Some(job)=>{tasks.spawn_local(read(job));},None=>break},
                        _=tasks.join_next(),if !tasks.is_empty()=>{},
                    }
                }
                while tasks.join_next().await.is_some(){}
            });
        }).map_err(|e|e.to_string())?;
        wait.recv().map_err(|e|e.to_string())??;Ok(tx)
    }
    pub(super) fn enqueue(file:File,offset:u64,length:usize,bytes:Vec<u8>,permit:ScanPermit,sender:oneshot::Sender<Completion>)->io::Result<()> {
        let tx=SERVICE.get_or_init(service).as_ref().map_err(|e|io::Error::other(e.clone()))?;
        tx.try_send(Job{file,offset,length,bytes,permit,sender}).map_err(|_|io::Error::other("io_uring queue full or unavailable; use the portable reader"))
    }
}

#[cfg(test)]
#[tokio::test]
async fn native_parallel_offsets_and_short_reads(){
    let dir=tempfile::tempdir().unwrap();let path=dir.path().join("data");
    let body:Vec<u8>=(0..131_072).map(|i|(i%251) as u8).collect();std::fs::write(&path,&body).unwrap();
    let scheduler=crate::types::ScanScheduler::new(Some(8)).unwrap();let token=tokio_util::sync::CancellationToken::new();
    let mut reads=Vec::new();
    for offset in [0,1,4095,4096,65536,body.len()-5,body.len(),body.len()+1] {
        let permit=tokio::time::timeout(std::time::Duration::from_secs(5),scheduler.acquire(1,&token)).await.unwrap().unwrap();
        let result=submit(open(&path).unwrap(),offset as u64,8192,permit);
        #[cfg(target_os="linux")]
        if result.as_ref().is_err_and(|e|unavailable_may_skip(&e.to_string())){eprintln!("Native io_uring unavailable in this test environment");return;}
        reads.push((offset,result.unwrap()));
    }
    for (offset,receiver) in reads {
        let (actual,_permit)=tokio::time::timeout(std::time::Duration::from_secs(5),receiver).await.unwrap().unwrap().unwrap();
        let start=offset.min(body.len());let end=(offset+8192).min(body.len());assert_eq!(actual,&body[start..end]);
    }
}

#[cfg(test)]
#[tokio::test]
async fn dropping_receivers_does_not_leak_admission_permits() {
    let dir=tempfile::tempdir().unwrap();
    let path=dir.path().join("a");
    std::fs::write(&path,vec![0x55;1024*1024]).unwrap();
    let scheduler=crate::types::ScanScheduler::new(Some(1)).unwrap();
    let token=tokio_util::sync::CancellationToken::new();
    for _ in 0..16 {
        let permit=tokio::time::timeout(std::time::Duration::from_secs(5),scheduler.acquire(1,&token)).await.unwrap().unwrap();
        let receiver=submit(open(&path).unwrap(),0,1024*1024,permit);
        #[cfg(target_os="linux")]
        if receiver.as_ref().is_err_and(|e|unavailable_may_skip(&e.to_string())){eprintln!("Native io_uring unavailable in this test environment");return;}
        drop(receiver.unwrap());
    }
    let permit=tokio::time::timeout(std::time::Duration::from_secs(5),scheduler.acquire(1,&token)).await.unwrap().unwrap();
    let (data,_permit)=tokio::time::timeout(std::time::Duration::from_secs(5),submit(open(&path).unwrap(),0,1024*1024,permit).unwrap()).await.unwrap().unwrap().unwrap();
    assert_eq!(data,vec![0x55;1024*1024]);
}
