//! Deterministic local query extraction. No network, persisted prompt,
//! inferred user identity, or embedding-model dependency.
use std::collections::BTreeMap;

const STOP:&str="a an and are as at be been being but by can could did do does doing for from had has have how i if in into is it its just me more my no not of on one or our please same should so than that the their them then there these they this those to too up us use very was we were what when where which who will with would you your before continue previous prompt find make implement all substantial optimizations everything";
pub(crate) fn terms(goal:&str)->Result<Vec<String>,String>{
    if goal.is_empty()||goal.len()>4096||goal.contains('\0'){
        return Err("Context goal must contain 1..4096 UTF-8 bytes without NUL".into());
    }
    let mut candidates=BTreeMap::<String,(u8,usize)>::new();
    let mut offer=|raw:&str,priority:u8,pos:usize|{
        let folded=raw.trim().to_lowercase();
        if folded.len()>128||folded.chars().take(3).count()<3||!folded.chars().any(char::is_alphanumeric){return;}
        // Capitalization can raise an ordinary word to technical priority.
        // It must not turn instruction boilerplate into search evidence.
        // Explicit quotes still allow a caller to request a literal stopword.
        if priority<3&&STOP.split_ascii_whitespace().any(|w|w==folded){return;}
        candidates.entry(folded).and_modify(|old|{if priority>old.0{*old=(priority,pos);}}).or_insert((priority,pos));
    };
    // Explicitly quoted phrases take priority. Unclosed quotes do not
    // swallow the remainder; normal token extraction still runs.
    for delimiter in ['"','\x60']{
        let mut start=None;
        for (i,c) in goal.char_indices(){
            if c!=delimiter{continue;}
            if let Some(s)=start.take(){offer(&goal[s..i],3,s);}
            else{start=Some(i+c.len_utf8());}
        }
    }
    let token_char=|c:char|c.is_alphanumeric()||matches!(c,'_'|'-'|'.'|'/'|'\\'|':'|'+'|'#');
    let word_edge=|c:char|c.is_alphanumeric()||matches!(c,'_'|'+'|'#');
    let separator=|c|matches!(c,'/'|'\\');
    let mut start=None;
    for (i,c) in goal.char_indices().chain(std::iter::once((goal.len(),' '))){
        if token_char(c)||(c=='~'&&goal[i+1..].starts_with(separator)){
            if start.is_none(){start=Some(i);}
        }else if let Some(s)=start.take(){
            let raw=&goal[s..i];
            // These path edges are part of the identifier. Removing them
            // would also make the exact matcher reject the real path as a suffix.
            let token=if raw.contains(separator){
                raw.trim_start_matches(|c|!word_edge(c)&&!separator(c)&&!matches!(c,'.'|'~'))
                    .trim_end_matches(|c|!word_edge(c)&&!separator(c))
            }else{
                raw.trim_matches(|c|!word_edge(c))
            };
            let technical=token.chars().any(|c|matches!(c,'_'|'-'|'.'|'/'|'\\'|':'|'+'|'#')||c.is_ascii_digit())
                || token.len()>=3&&token.bytes().all(|b|b.is_ascii_uppercase()||b.is_ascii_digit());
            offer(token,if technical{2}else{1},s);
        }
    }
    let mut ranked=candidates.into_iter().collect::<Vec<_>>();
    ranked.sort_unstable_by(|(a,(ap,ai)),(b,(bp,bi))|bp.cmp(ap).then_with(||b.len().cmp(&a.len())).then_with(||ai.cmp(bi)).then_with(||a.cmp(b)));
    let mut out=ranked.into_iter().take(8).map(|(s,_)|s).collect::<Vec<_>>();
    if out.is_empty(){return Err("No searchable context terms found; supply project identifiers or explicit terms".into());}
    out.sort_unstable();
    Ok(out)
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn uppercase_boilerplate_does_not_displace_search_terms(){
        let lower="please continue the same previous prompt before implement all substantial optimizations everything thermal throttling";
        let upper=lower.to_ascii_uppercase();
        let expected=vec!["thermal".to_owned(),"throttling".to_owned()];
        assert_eq!(terms(lower).unwrap(),expected);
        assert_eq!(terms(&upper).unwrap(),expected);
        assert!(terms("PLEASE CONTINUE THE SAME PROMPT AS BEFORE").is_err());
        assert!(terms("Find \"ALL\" in ABI diagnostics").unwrap().contains(&"all".into()));
        assert!(terms("USB ABI ARM64").unwrap().contains(&"abi".into()));
    }
    #[test]
    fn extracts_technical_identifiers_and_phrases_with_bounded_output(){
        let goal="Please continue from the \"renderer ABI\" failure in src/render.rs, SceGxm and ARMv7 on ÉTÉ.";
        let words=terms(goal).unwrap();
        for expected in ["renderer abi","src/render.rs","armv7","été"]{assert!(words.iter().any(|s|s==expected),"{words:?}");}
        assert!(words.len()<=8&&!words.iter().any(|s|s=="please"||s=="continue"));
        assert!(terms("please continue the same prompt as before").is_err());
        assert!(terms(&"x".repeat(4097)).is_err());
        assert!(terms("abc\0def").is_err());
        assert_eq!(terms(goal).unwrap(),words);
        assert!(terms("C++ and C# runtime").unwrap().contains(&"c++".to_owned()));
    }

    #[test]
    fn preserves_exact_path_edges_in_goals(){
        for path in ["/opt/Build/receipt.txt", "./build/receipt.txt", "../output/",
            "~/out/results.tsv", "out/results/", r"\\buildnas\leases\current.bin",
            r".\out\receipt.txt", r"D:\project\work\state.txt"]{
            let expected=vec![path.to_lowercase()];
            assert_eq!(terms(&format!("({path}).")).unwrap(),expected);
            assert_eq!(terms(&format!("Find \"{path}\"")).unwrap(),expected);
        }
        assert_eq!(terms(".staging. alpha~beta").unwrap(),vec!["alpha","beta","staging"]);
    }
}
