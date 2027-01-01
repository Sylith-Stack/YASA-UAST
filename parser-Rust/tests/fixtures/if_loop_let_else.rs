// Control-flow expression fixture: if/loop result values, if-let, let-else, non-ASCII loc.

fn pick(flag: bool) -> i32 {
    let value = if flag { 1 } else { 2 };
    let maybe = if let Some(v) = Some(value) { v } else { 0 };
    let picked = loop {
        if flag {
            break value + 1;
        }
        break maybe;
    };
    let Some(found) = Some(picked) else { return 0; };
    let simple = picked else { return 1; };
    found + simple
}

fn non_ascii_loc() {
    let s = "中文😀"; let t = 1;
    let label = "é";
}
