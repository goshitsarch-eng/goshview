use std::path::PathBuf;

use super::*;
use crate::VideoCodec;

mod c_port;
mod dump;
mod viewer;

fn testdata() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/sdp/testdata")
}

/// Every offer in `testdata` parses and is answered exactly as by the C.
#[test]
fn matches_the_c_on_the_golden_offers() {
    let mut offers: Vec<PathBuf> = std::fs::read_dir(testdata())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sdp"))
        .collect();
    offers.sort();
    assert!(offers.len() >= 90, "only {} offers", offers.len());

    for path in offers {
        let sdp = std::fs::read_to_string(&path).unwrap();
        let golden = std::fs::read_to_string(path.with_extension("golden")).unwrap();
        assert_eq!(dump::dump(&sdp), golden, "{}", path.display());
    }
}
