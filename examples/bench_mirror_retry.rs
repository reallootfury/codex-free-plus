//! Escape-heavy mirror responses with optional unrelated image content.
use codex_free::{output_budget::{approx_token_count,fill_text_mirror_with_budget},types::{ToolContent,ToolResult}};
fn main(){
    let mixed=std::env::args().any(|arg|arg=="--mixed");
    let payload="\u{0001}\n\t\\\"é🦀".repeat(16000);
    let ceiling=approx_token_count(&payload);
    let mut fixture=ToolResult::text(payload);
    if mixed{fixture.content.push(ToolContent::Image{data:"A".repeat(4*1024*1024),mime_type:"image/png".into()});}
    for _ in 0..128{
        let mut result=fixture.clone();
        assert!(fill_text_mirror_with_budget(&mut result,ceiling));assert!(!result.is_error);
        let mirror=result.structured_content.as_ref().unwrap();
        assert_eq!(mirror["content"].as_str().unwrap(),result.joined_text());
        assert!((serde_json::to_vec(mirror).unwrap().len() as u64).div_ceil(4)<=ceiling);
        assert_eq!(result.content.len(),if mixed{2}else{1});
        if mixed{assert!(matches!(&result.content[1],ToolContent::Image{data,..} if data.len()==4*1024*1024));}
        std::hint::black_box(result);
    }
}
