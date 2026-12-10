//! Explicit local operator command, not an MCP execution-policy bypass.
//! Managed cache settings are passed only to child processes. The user's
//! existing compiler cache, remote storage configuration and CMakeCache.txt
//! are never edited directly.
use anyhow::{Context,Result,bail};
use clap::{Args,ValueEnum};
use std::{fs,io::{Read,Write},path::{Path,PathBuf},process::Command};

#[derive(Clone,Copy,Debug,ValueEnum)]
pub enum CacheAction { Status, Build, Trim, Stop }
#[derive(Clone,Copy,Debug,ValueEnum,PartialEq,Eq)]
pub enum CacheBackend { Ccache, Sccache }
#[derive(Debug,Args)]
pub struct CacheArgs {
    #[arg(value_enum)] pub action:CacheAction,
    #[arg(long,value_enum,default_value="ccache")] pub backend:CacheBackend,
    #[arg(long,default_value_t=512,value_parser=clap::value_parser!(u32).range(64..=16384))] pub budget_mib:u32,
    #[arg(long,default_value_t=4,value_parser=clap::value_parser!(u32).range(1..=64))] pub jobs:u32,
    /// Explicitly configure an existing tree with ccache if launchers are empty.
    #[arg(long)] pub configure:bool,
    /// Required for eviction of old entries from this managed cache only.
    #[arg(long)] pub confirm_trim:bool,
}
const MARKER:&str="codex-free-managed-ccache-v1";
fn real_dir(path:&Path)->Result<()> {
    let meta=fs::symlink_metadata(path)?;
    if !meta.is_dir()||meta.file_type().is_symlink(){bail!("Expected a real directory: {}",path.display());}
    #[cfg(windows)]
    {use std::os::windows::fs::MetadataExt;if meta.file_attributes()&0x400!=0{bail!("Reparse-point directory refused");}}
    Ok(())
}
fn private(path:&Path)->Result<()> {
    real_dir(path)?;
    #[cfg(unix)]
    {use std::os::unix::fs::MetadataExt;let meta=fs::symlink_metadata(path)?;if meta.uid()!=unsafe{libc::geteuid()}||meta.mode()&0o077!=0{bail!("Managed cache directory must be user-owned and private (0700)");}}
    Ok(())
}
fn create_private(path:&Path)->Result<()> {
    let b=fs::DirBuilder::new();
    #[cfg(unix)] let b={use std::os::unix::fs::DirBuilderExt;let mut b=b;b.mode(0o700);b};
    b.create(path)?;private(path)
}
fn write_new(path:&Path,bytes:&[u8])->Result<()> {
    let mut options=fs::OpenOptions::new();options.write(true).create_new(true);
    #[cfg(unix)] {use std::os::unix::fs::OpenOptionsExt;options.mode(0o600);}
    let mut f=options.open(path)?;f.write_all(bytes)?;f.sync_data()?;Ok(())
}
fn read_small(path:&Path,limit:u64)->Result<Vec<u8>> {
    let meta=fs::symlink_metadata(path)?;
    if !meta.is_file()||meta.file_type().is_symlink()||meta.len()>limit{bail!("Invalid managed file: {}",path.display());}
    #[cfg(windows)]{use std::os::windows::fs::MetadataExt;if meta.file_attributes()&0x400!=0{bail!("Reparse-point file refused");}}
    let mut options=fs::OpenOptions::new();options.read(true);
    #[cfg(unix)]{use std::os::unix::fs::OpenOptionsExt;options.custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK);}
    let file=options.open(path)?;if !file.metadata()?.is_file(){bail!("Managed file is not regular");}
    let mut data=Vec::new();file.take(limit+1).read_to_end(&mut data)?;if data.len() as u64>limit{bail!("Managed file exceeds limit");}Ok(data)
}
fn operator_command(root:&Path,program:&str)->Result<Command>{
    let path=std::env::var_os("PATH").context("PATH is not set")?;
    let paths:Vec<_>=std::env::split_paths(&path).filter(|p|p.is_absolute()).collect();
    let exe=paths.iter().map(|p|p.join(if cfg!(windows){format!("{program}.exe")}else{program.to_owned()})).find(|p|{
        let Ok(meta)=fs::metadata(p)else{return false;};if !meta.is_file(){return false;}
        #[cfg(unix)]{use std::os::unix::fs::PermissionsExt;meta.permissions().mode()&0o111!=0}
        #[cfg(not(unix))]{true}
    }).with_context(||format!("{program} is not installed on absolute PATH"))?;
    let mut cmd=Command::new(exe);cmd.current_dir(root).env("PATH",std::env::join_paths(paths)?);Ok(cmd)
}
struct Managed {root:PathBuf,data:PathBuf,config:PathBuf,tmp:PathBuf}
impl Managed {
    fn open(root:&Path,create:bool)->Result<Self>{
        let build=root.join("build");real_dir(&build)?;
        let cache=build.join(".codex-free-ccache");let data=cache.join("data");let config=cache.join("ccache.conf");let tmp=cache.join("tmp");
        let identity=format!("{MARKER}\n{}\n",root.display());let marker=cache.join("owner");
        match fs::symlink_metadata(&cache){
            Err(e) if e.kind()==std::io::ErrorKind::NotFound&&create=>{
                // New private directory only. Interrupted creation refuses
                // subsequent use instead of claiming an unrelated cache.
                create_private(&cache)?;create_private(&data)?;create_private(&tmp)?;write_new(&config,b"")?;write_new(&marker,identity.as_bytes())?;
            }
            Ok(_)=>{},
            Err(e)=>return Err(e.into()),
        }
        private(&cache)?;private(&data)?;private(&tmp)?;
        if read_small(&marker,8192)?!=identity.as_bytes(){bail!("Managed cache owner marker does not match this project");}
        if !read_small(&config,4096)?.is_empty(){bail!("Managed ccache configuration was modified; refusing inherited settings");}
        Ok(Self{root:root.to_path_buf(),data,config,tmp})
    }
    fn command(&self,program:&str,budget:u32)->Result<Command>{
        // Absolute PATH entries only; do not select a project-local executable
        // through a relative PATH component. Operator CLI does not load server config.
        let mut cmd=operator_command(&self.root,program)?;
        for (key,_) in std::env::vars_os(){if key.to_string_lossy().to_ascii_uppercase().starts_with("CCACHE_"){cmd.env_remove(key);}}
        cmd.env("CCACHE_DIR",&self.data).env("CCACHE_CONFIGPATH",&self.config).env("CCACHE_TEMPDIR",&self.tmp)
            .env("CCACHE_MAXSIZE",format!("{budget}MiB")).env("CCACHE_REMOTE_STORAGE","").env("CCACHE_NOREMOTE_ONLY","1");
        Ok(cmd)
    }
}
fn check_tree(root:&Path,configure:bool)->Result<bool>{
    real_dir(&root.join("build"))?;
    if !root.join("CMakeLists.txt").is_file(){bail!("CMakeLists.txt is missing");}
    let text=String::from_utf8(read_small(&root.join("build/CMakeCache.txt"),4*1024*1024)?)?;
    let field=|prefix:&str|text.lines().find_map(|l|l.strip_prefix(prefix)).map(str::to_owned);
    let generator=field("CMAKE_GENERATOR:INTERNAL=").context("CMake generator missing")?;
    if !(generator=="Ninja"||generator=="Ninja Multi-Config"||generator.ends_with("Makefiles")){bail!("Compiler cache requires a Ninja or Makefiles generator");}
    let home=field("CMAKE_HOME_DIRECTORY:INTERNAL=").context("CMake source identity missing")?;
    if Path::new(&home).canonicalize()?!=root{bail!("CMake build belongs to a different project");}
    let mut found=[false;2];
    for line in text.lines(){for (i,prefix) in ["CMAKE_C_COMPILER_LAUNCHER:","CMAKE_CXX_COMPILER_LAUNCHER:"].iter().enumerate(){
        if line.starts_with(prefix)&&let Some((_,value))=line.split_once('='){
            if !value.is_empty()&&value!="ccache"{bail!("Existing compiler launcher differs from ccache");}found[i]=value=="ccache";
        }
    }}
    if found.iter().all(|v|*v){Ok(false)}else if configure{Ok(true)}else{bail!("Tree is not configured with ccache; use --configure explicitly")}
}
fn checked(cmd:&mut Command)->Result<()> {let status=cmd.status()?;if !status.success(){bail!("Managed compiler-cache subprocess failed: {status}");}Ok(())}
pub fn run(root:&Path,args:CacheArgs)->Result<()> {
    let root=root.canonicalize()?;
    if args.backend==CacheBackend::Sccache{
        #[cfg(unix)]{return sccache::run(&root,args);}
        #[cfg(not(unix))]{bail!("Managed sccache requires a private Unix socket; Windows is not enabled");}
    }
    if args.confirm_trim&&!matches!(args.action,CacheAction::Trim){bail!("--confirm-trim applies only to trim");}
    if args.configure&&!matches!(args.action,CacheAction::Build){bail!("--configure applies only to build");}
    match args.action {
        CacheAction::Build=>{
            let configure=check_tree(&root,args.configure)?;
            let managed=Managed::open(&root,true)?;
            // Check the cache executable before allowing configure or build.
            checked(managed.command("ccache",args.budget_mib)?.arg("--version"))?;
            if configure{checked(managed.command("cmake",args.budget_mib)?.args(["-S",".","-B","build","-DCMAKE_C_COMPILER_LAUNCHER=ccache","-DCMAKE_CXX_COMPILER_LAUNCHER=ccache"]))?;}
            checked(managed.command("cmake",args.budget_mib)?.args(["--build","build","--parallel",&args.jobs.to_string()]))?;
            checked(managed.command("ccache",args.budget_mib)?.arg("--show-stats"))?;
        }
        CacheAction::Status=>{let managed=Managed::open(&root,false)?;checked(managed.command("ccache",args.budget_mib)?.arg("--show-stats"))?;}
        CacheAction::Trim=>{
            if !args.confirm_trim{bail!("Explicit --confirm-trim required; only managed cache entries may be evicted");}
            let managed=Managed::open(&root,false)?;
            checked(managed.command("ccache",args.budget_mib)?.arg("--cleanup"))?;
            checked(managed.command("ccache",args.budget_mib)?.arg("--show-stats"))?;
        }
        CacheAction::Stop=>bail!("ccache has no server to stop"),
    }
    Ok(())
}

#[cfg(unix)]
mod sccache {
    use super::*;
    use std::os::unix::{fs::{FileTypeExt,MetadataExt,OpenOptionsExt},net::UnixStream};
    use std::time::Duration;
    const OWNER:&str="codex-free-managed-sccache-v1";
    struct Cache{root:PathBuf,dir:PathBuf,data:PathBuf,config:PathBuf,socket:PathBuf,_lock:fs::File}
    impl Drop for Cache{
        fn drop(&mut self){
            // Explicit unlock also releases the lock if a concurrent fork
            // briefly inherited this open file description before exec.
            let _=self._lock.unlock();
        }
    }
    impl Cache{
        fn open(root:&Path,create:bool)->Result<Self>{
            if !root.join("Cargo.toml").is_file(){bail!("Cargo.toml is missing");}
            let target=root.join("target");
            if create && !target.exists(){fs::create_dir(&target)?;}
            real_dir(&target)?;
            let dir=target.join(".cf-sccache");let data=dir.join("data");let config=dir.join("config.toml");let socket=dir.join("server.sock");
            // Reject invalid or too-long UDS strings before any daemon can
            // fall back to a default TCP listener. No escaped paths.
            if !socket.to_str().is_some_and(|s|s.len()<100&&s.bytes().all(|b|b.is_ascii_graphic()&&b!=b'\\')){bail!("Managed sccache requires an ASCII Unix socket path shorter than 100 bytes without backslashes or whitespace");}
            let owner=dir.join("owner");let identity=format!("{OWNER}\n{}\n",root.display());
            match fs::symlink_metadata(&dir){
                Err(e) if e.kind()==std::io::ErrorKind::NotFound&&create=>{create_private(&dir)?;create_private(&data)?;write_new(&config,b"")?;write_new(&owner,identity.as_bytes())?;}
                Ok(_)=>{},Err(e)=>return Err(e.into()),
            }
            private(&dir)?;private(&data)?;
            if read_small(&owner,8192)?!=identity.as_bytes()||!read_small(&config,4096)?.is_empty(){bail!("Managed sccache identity or config mismatch");}
            let lock=fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK).open(dir.join("operator.lock"))?;
            let meta=lock.metadata()?;
            if !meta.is_file()||meta.uid()!=unsafe{libc::geteuid()}||meta.mode()&0o077!=0{bail!("Invalid managed sccache lock");}
            lock.try_lock().map_err(|_|anyhow::anyhow!("Managed sccache is busy"))?;
            Ok(Self{root:root.to_path_buf(),dir,data,config,socket,_lock:lock})
        }
        fn command(&self,program:&str,budget:u32)->Result<Command>{
            let mut cmd=operator_command(&self.root,program)?;
            for (key,_) in std::env::vars_os(){if key.to_string_lossy().to_ascii_uppercase().starts_with("SCCACHE_"){cmd.env_remove(key);}}
            cmd.env("SCCACHE_CONF",&self.config).env("SCCACHE_DIR",&self.data)
                .env("SCCACHE_SERVER_UDS",&self.socket).env("SCCACHE_SERVER_PORT","0")
                .env("SCCACHE_CACHE_SIZE",format!("{budget}M")).env("SCCACHE_IDLE_TIMEOUT","600");
            Ok(cmd)
        }
        fn socket_live(&self)->Result<bool>{
            match fs::symlink_metadata(&self.socket){
                Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(false),Err(e)=>Err(e.into()),
                Ok(m)=>{
                    if !m.file_type().is_socket()||m.uid()!=unsafe{libc::geteuid()}{bail!("Unexpected managed socket object");}
                    match UnixStream::connect(&self.socket){Ok(_)=>Ok(true),Err(e) if matches!(e.kind(),std::io::ErrorKind::ConnectionRefused|std::io::ErrorKind::NotFound)=>Ok(false),Err(e)=>Err(e.into())}
                }
            }
        }
        fn stop(&self,budget:u32)->Result<()>{
            if !self.socket_live()?{println!("Managed sccache is stopped");return Ok(());}
            checked(self.command("sccache",budget)?.arg("--stop-server"))?;
            for _ in 0..100{if !self.socket_live()?{return Ok(());}std::thread::sleep(Duration::from_millis(20));}
            bail!("Managed sccache did not stop; retry compiler-cache --backend sccache stop")
        }
        fn supported_version(&self,budget:u32)->Result<()> {
            let version=self.command("sccache",budget)?.arg("--version").output()?;
            if !version.status.success(){bail!("Cannot verify sccache version");}
            let version=String::from_utf8(version.stdout)?;
            let parsed=version.trim().strip_prefix("sccache ").and_then(|s|{
                let parts=s.split('.').map(str::parse::<u32>).collect::<std::result::Result<Vec<_>,_>>().ok()?;
                (parts.len()==3).then(||(parts[0],parts[1],parts[2]))
            });
            if !parsed.is_some_and(|v|v>=(0,20,1)){bail!("Managed sccache requires version 0.20.1 or newer with Unix socket support");}Ok(())
        }
        fn status(&self)->Result<()> {
            println!("Managed sccache daemon: {}",if self.socket_live()?{"active"}else{"stopped"});
            let receipt=self.dir.join("last-stats.txt");
            match fs::symlink_metadata(&receipt){
                Err(e) if e.kind()==std::io::ErrorKind::NotFound=>println!("No completed-build statistics yet"),
                Err(e)=>return Err(e.into()),
                Ok(_)=>println!("Last successful build statistics (historical):\n{}",String::from_utf8(read_small(&receipt,64*1024)?)?),
            }
            Ok(())
        }
        fn record_stats(&self,budget:u32)->Result<()> {
            let result=self.command("sccache",budget)?.arg("--show-stats").output()?;
            if !result.status.success(){bail!("Managed sccache statistics failed: {}",result.status);}
            if result.stdout.len()>64*1024{bail!("Managed sccache statistics exceed receipt limit");}
            std::io::stdout().write_all(&result.stdout)?;
            let mut receipt=tempfile::NamedTempFile::new_in(&self.dir)?;
            receipt.write_all(&result.stdout)?;receipt.as_file().sync_data()?;
            receipt.persist(self.dir.join("last-stats.txt"))?;Ok(())
        }
    }
    pub(super) fn run(root:&Path,args:CacheArgs)->Result<()> {
        if args.configure||args.confirm_trim||matches!(args.action,CacheAction::Trim){bail!("Managed sccache uses Cargo; use its size target for automatic eviction, not ccache configure/trim flags");}
        // Status does not start a daemon or apply a new size target.
        if matches!(args.action,CacheAction::Status){return Cache::open(root,false)?.status();}
        // Verify the executable before creating any cache directories.
        operator_command(root,"sccache")?;
        let cache=Cache::open(root,matches!(args.action,CacheAction::Build))?;
        cache.supported_version(args.budget_mib)?;
        if matches!(args.action,CacheAction::Stop){return cache.stop(args.budget_mib);}
        if cache.socket_live()?{bail!("Managed server already active; stop it explicitly before a new build or status request");}
        checked(cache.command("sccache",args.budget_mib)?.arg("--start-server"))?;
        if !cache.socket_live()?{bail!("sccache did not bind its managed Unix socket; refusing to use a fallback server");}
        let result=(||->Result<()>{
            if matches!(args.action,CacheAction::Build){
                let wrapper=cache.command("sccache",args.budget_mib)?.get_program().to_owned();
                let output=cache.dir.join("build");
                if output.exists(){real_dir(&output)?;}
                checked(cache.command("cargo",args.budget_mib)?.env("RUSTC_WRAPPER",wrapper).env("RUSTC_WORKSPACE_WRAPPER","").env("CARGO_INCREMENTAL","0")
                    .args(["build","--release","--locked","--jobs",&args.jobs.to_string(),"--target-dir"]).arg(output))?;
            }
            cache.record_stats(args.budget_mib)
        })();
        // Always stop the owned daemon, including after a failed build.
        let stop=cache.stop(args.budget_mib);
        match (result,stop){(Ok(()),Ok(()))=>Ok(()),(Err(e),Ok(()))|(Ok(()),Err(e))=>Err(e),(Err(e),Err(s))=>bail!("{e:#}; daemon shutdown also failed: {s:#}")}
    }
    #[cfg(test)]
    #[test]
    fn owned_socket_and_single_cache_operator(){
        let fixture=tempfile::Builder::new().prefix("cf-sc-").tempdir_in("/tmp").unwrap();
        let root=fixture.path().canonicalize().unwrap();fs::write(root.join("Cargo.toml"),"").unwrap();
        let cache=Cache::open(&root,true).unwrap();assert!(!cache.socket_live().unwrap());
        assert!(Cache::open(&root,false).err().unwrap().to_string().contains("busy"));
        fs::write(&cache.socket,b"not a socket").unwrap();assert!(cache.socket_live().is_err());
        drop(cache);Cache::open(&root,false).unwrap_or_else(|e|panic!("cache lock not released: {e:#}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn managed_cache_rejects_unowned_and_modified_configuration(){
        let dir=tempfile::tempdir().unwrap();let root=dir.path().canonicalize().unwrap();fs::create_dir(root.join("build")).unwrap();
        assert!(Managed::open(&root,false).is_err());
        let m=Managed::open(&root,true).unwrap();assert!(m.data.is_dir());assert!(Managed::open(&root,false).is_ok());
        fs::write(&m.config,b"remote_storage = unsafe\n").unwrap();assert!(Managed::open(&root,false).is_err());
    }
    #[test]
    fn configured_tree_matches_project_and_never_overwrites_different_launcher(){
        let dir=tempfile::tempdir().unwrap();let root=dir.path().canonicalize().unwrap();fs::create_dir(root.join("build")).unwrap();fs::write(root.join("CMakeLists.txt"),"").unwrap();
        let cache=root.join("build/CMakeCache.txt");let prefix=format!("CMAKE_HOME_DIRECTORY:INTERNAL={}\nCMAKE_GENERATOR:INTERNAL=Ninja\n",root.display());
        fs::write(&cache,&prefix).unwrap();assert!(check_tree(&root,false).is_err());assert!(check_tree(&root,true).unwrap());
        let valid=format!("{prefix}CMAKE_C_COMPILER_LAUNCHER:STRING=ccache\nCMAKE_CXX_COMPILER_LAUNCHER:STRING=ccache\n");
        fs::write(&cache,&valid).unwrap();assert!(!check_tree(&root,false).unwrap());assert_eq!(fs::read_to_string(&cache).unwrap(),valid);
        fs::write(&cache,valid.replace("ccache","sccache")).unwrap();assert!(check_tree(&root,true).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn managed_cache_refuses_redirected_directory(){
        let dir=tempfile::tempdir().unwrap();let external=tempfile::tempdir().unwrap();let root=dir.path().canonicalize().unwrap();fs::create_dir(root.join("build")).unwrap();
        std::os::unix::fs::symlink(external.path(),root.join("build/.codex-free-ccache")).unwrap();assert!(Managed::open(&root,true).is_err());
        assert_eq!(fs::read_dir(external.path()).unwrap().count(),0);
    }
}
