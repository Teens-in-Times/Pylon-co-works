use super::*;

fn insert(repo: &EventRepo, key: &str, sequence: i64, raw: &str, typed: &str) {
    repo.conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO canonical_events
         (owner_key, sequence, client_generation, occurred_at, received_at, event_type,
          payload_version, raw_payload, typed_payload, created_at)
         VALUES (?1, ?2, 1, 't', 't', 'user.message', 1, ?3, ?4, 1)",
            params![key, sequence, raw, typed],
        )
        .unwrap();
}

#[test]
fn search_hits_literal_phrase_orders_decoded_keys_before_limiting() {
    let repo = EventRepo::open_in_memory().unwrap();
    // These include pairs whose order differs between serialized and decoded text.
    let profiles = ["a", "a!", "中", "\"", "\\", "\n", "A", "🌳"];
    for profile in profiles {
        let key = serde_json::to_string(&[profile, "b", "c"]).unwrap();
        insert(&repo, &key, 7, "中 N%_\\E X", "n%_\\e x");
        insert(&repo, &key, 2, "not here", "n%_\\e x");
    }
    let keys = ordered_keys(&repo.conn.lock().unwrap()).unwrap().unwrap();
    assert_eq!(keys.len(), profiles.len());
    let hits = repo.search_hits("n%_\\e x", 11).unwrap();
    let mut expected = profiles;
    expected.sort_unstable();
    assert_eq!(
        hits.iter()
            .map(|h| (h.profile_id.as_str(), h.sequence, h.match_offset))
            .collect::<Vec<_>>(),
        expected
            .iter()
            .flat_map(|p| [(*p, 2, Some(1)), (*p, 7, Some(3))])
            .take(11)
            .collect::<Vec<_>>()
    );
}

#[test]
fn search_hits_legacy_aliases_interleave_sequences_and_non_string_keys_keep_their_order() {
    let repo = EventRepo::open_in_memory().unwrap();
    let canonical = r#"["a","b","c"]"#;
    let alias = r#"[ "\u0061", "b", "c" ]"#;
    for (key, seq) in [
        (canonical, 2),
        (canonical, 4),
        (alias, 1),
        (alias, 3),
        (r#"[5,"b","c"]"#, 9),
    ] {
        insert(&repo, key, seq, "get me", "");
    }
    assert!(ordered_keys(&repo.conn.lock().unwrap()).unwrap().is_none());
    let hits = repo.search_hits("get me", 4).unwrap();
    assert_eq!(
        hits.iter()
            .map(|h| (h.profile_id.as_str(), h.sequence))
            .collect::<Vec<_>>(),
        [("", 9), ("a", 1), ("a", 2), ("a", 3)]
    );
}

#[test]
fn search_hits_unmatched_corrupt_owner_does_not_invalidate_valid_hits() {
    let repo = EventRepo::open_in_memory().unwrap();
    insert(&repo, "malformed", 1, "broken row", "");
    insert(&repo, r#"["a","b","c"]"#, 2, "ordinary row", "");
    assert!(repo.search_hits("missing", 2).unwrap().is_empty());
    assert_eq!(repo.search_hits("ordinary", 1).unwrap()[0].sequence, 2);
    assert!(repo.search_hits("broken", 1).is_err());
    assert!(repo.search_hits("broken", 0).unwrap().is_empty());
}

#[test]
fn search_hits_many_owners_use_one_global_search() {
    let repo = EventRepo::open_in_memory().unwrap();
    assert!(repo.search_hits("", 50).unwrap().is_empty());
    for i in (0..MAX_SEARCH_OWNERS).rev() {
        insert(
            &repo,
            &format!(r#"["p","a","s{i:04}"]"#),
            1,
            "ordinary row",
            "",
        );
    }
    assert_eq!(
        ordered_keys(&repo.conn.lock().unwrap())
            .unwrap()
            .unwrap()
            .len(),
        MAX_SEARCH_OWNERS as usize
    );
    insert(&repo, r#"["a","b","c"]"#, 3, "ordinary row", "");
    assert!(ordered_keys(&repo.conn.lock().unwrap()).unwrap().is_none());
    let hits = repo.search_hits("ordinary", 2).unwrap();
    assert_eq!(
        hits.iter()
            .map(|h| h.local_session_id.as_str())
            .collect::<Vec<_>>(),
        ["c", "s0000"]
    );
}
