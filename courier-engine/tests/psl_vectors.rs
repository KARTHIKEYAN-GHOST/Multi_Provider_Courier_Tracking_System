//! The public suffix parser answers every shared vector exactly as the AI service's does
//! (`courier-ai-repair/tests/test_psl.py` reads the same file). A host the two disagree on
//! could be one the AI may reach while the Engine never approved its domain, or the reverse.

use courier_engine::services::psl;
use serde_json::Value;

const VECTORS: &str = include_str!("../../courier-contracts/psl_vectors.json");

#[test]
fn every_shared_vector_gets_the_same_answer_as_in_python() {
    let vectors: Vec<Value> = serde_json::from_str(VECTORS).expect("the vectors are JSON");
    assert!(vectors.len() >= 40, "at least 40 vectors are kept");
    let mut wrong = Vec::new();
    for vector in &vectors {
        let host = vector["host"].as_str().expect("host");
        let registrable = vector["registrable"].as_str().map(str::to_owned);
        let suffix = vector["public_suffix"].as_str().map(str::to_owned);
        let acceptable = vector["acceptable"].as_bool().expect("acceptable");
        if psl::registrable(host) != registrable
            || psl::public_suffix(host) != suffix
            || psl::acceptable_domain(host) != acceptable
        {
            wrong.push(format!(
                "{host}: registrable {:?}, suffix {:?}, acceptable {}",
                psl::registrable(host),
                psl::public_suffix(host),
                psl::acceptable_domain(host)
            ));
        }
    }
    assert!(wrong.is_empty(), "vectors answered differently: {wrong:#?}");
}

#[test]
fn a_look_alike_or_suffix_never_gets_a_domain_of_its_own() {
    // A host under the courier's name on someone else's domain is that other domain.
    assert_eq!(
        psl::registrable("skyking.co.evil.com").as_deref(),
        Some("evil.com")
    );
    // A punycode label, an address or a public suffix has no registrable domain at all.
    assert_eq!(psl::registrable("xn--skykng-yya.co"), None);
    assert_eq!(psl::registrable("169.254.169.254"), None);
    assert_eq!(psl::registrable("co.in"), None);
    assert_eq!(psl::domain_for_host("acme.vercel.app"), None);
    assert_eq!(
        psl::domain_for_host("live.skyking.co").as_deref(),
        Some("skyking.co")
    );
}
