//! The embedded Public Suffix List, shared by every crate that needs it
//! (renderer cache keys and block lists, extractor email validation), so the
//! binary carries one copy.

use publicsuffix::List;
use std::sync::OnceLock;

static PSL: OnceLock<List> = OnceLock::new();

/// The parsed list. Parsed once, on first use.
pub fn list() -> &'static List {
    PSL.get_or_init(|| {
        include_str!("public_suffix_list.dat")
            .parse()
            .expect("embedded PSL must parse")
    })
}
