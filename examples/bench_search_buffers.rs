//! Isolated exact-file search buffer sweep, matching the production streaming loop.
use std::io::{Read, Write};
use memchr::memmem::Finder;
fn main(){
    let args:Vec<_>=std::env::args().collect();
    let chunk=args[1].parse::<usize>().unwrap()*1024;
    assert!([65536,131072,262144,524288,1048576].contains(&chunk));
    let early=args.iter().any(|a|a=="--early");
    let dir=tempfile::tempdir().unwrap();let path=dir.path().join("fixture.txt");
    let mut f=std::fs::File::create(&path).unwrap();
    let mut block=vec![b'x';1024*1024];
    if early {block[65533..65539].copy_from_slice(b"NEEDLE");}
    for _ in 0..32 {f.write_all(&block).unwrap();}drop(f);
    let finder=Finder::new(b"NEEDLE");let overlap=5;
    for _ in 0..if early{512}else{32}{
        let mut f=std::fs::File::open(&path).unwrap();let mut buffer=vec![0;chunk+overlap];let mut carry=0;let mut first=true;let mut found=false;
        loop{let n=f.read(&mut buffer[carry..carry+chunk]).unwrap();if n==0{break;}
            if first{assert!(memchr::memchr(0,&buffer[..n.min(8192)]).is_none());first=false;}
            let end=carry+n;if finder.find(&buffer[..end]).is_some(){found=true;break;}
            carry=end.min(overlap);buffer.copy_within(end-carry..end,0);
        }
        assert_eq!(found,early);std::hint::black_box(found);
    }
}
