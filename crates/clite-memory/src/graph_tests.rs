use super::*;
use crate::vault::MemoryVault;

fn vault() -> (tempfile::TempDir, MemoryVault) {
    let dir = tempfile::tempdir().unwrap();
    let vault = MemoryVault::open(&dir.path().join("memories").join("vault.sqlite3"), 64).unwrap();
    (dir, vault.with_hook_home(None))
}

fn relate(v: &MemoryVault, s: &str, p: &str, o: &str) -> i64 {
    v.relate(NewRelation::new(s, p, o).origin("user_said")).unwrap().0
}

/// The example from the plan: a supplier, a material, a product and the customers who buy it.
fn supply_chain(v: &MemoryVault) {
    relate(v, "Supplier A", "memasok", "resin PLA");
    relate(v, "resin PLA", "bahan untuk", "bracket rak");
    relate(v, "Toko Maju", "memesan", "bracket rak");
    relate(v, "CV Sinar", "memesan", "bracket rak");
    relate(v, "Supplier B", "memasok", "baut M4");
}

#[test]
fn saying_a_relation_again_refreshes_it_instead_of_adding_one() {
    let (_d, v) = vault();
    let (first, new) =
        v.relate(NewRelation::new("Supplier A", "memasok", "resin").origin("inferred")).unwrap();
    assert!(new);
    let (again, new) =
        v.relate(NewRelation::new("supplier a.", "Memasok", "Resin").origin("user_said")).unwrap();
    assert_eq!(first, again);
    assert!(!new);
    assert_eq!(v.relation(first).unwrap().origin, "user_said", "the stronger origin wins");
    assert_eq!(v.graph_counts(), (1, 2));
}

#[test]
fn a_walk_follows_links_either_way_to_the_customers_hit() {
    let (_d, v) = vault();
    supply_chain(&v);
    let steps = v.explore("supplier a", 3);
    let reached: Vec<&str> = steps.iter().map(|s| s.reached.as_str()).collect();
    assert_eq!(steps[0].hop, 1);
    assert!(reached.contains(&"resin PLA"));
    assert!(reached.contains(&"bracket rak"));
    assert!(reached.contains(&"Toko Maju") && reached.contains(&"CV Sinar"));
    assert!(!reached.contains(&"baut M4"), "another supplier's part is not connected");
    let one_hop = v.explore("Supplier A", 1);
    assert_eq!(one_hop.len(), 1);
    assert!(steps_text(&steps).contains("Supplier A —memasok→ resin PLA"));
}

#[test]
fn a_path_names_each_link_between_two_things() {
    let (_d, v) = vault();
    supply_chain(&v);
    let chain = v.path("Supplier A", "toko maju", 4).unwrap();
    let lines: Vec<String> = chain.iter().map(Relation::line).collect();
    assert_eq!(
        lines,
        [
            "Supplier A —memasok→ resin PLA",
            "resin PLA —bahan untuk→ bracket rak",
            "Toko Maju —memesan→ bracket rak"
        ]
    );
    assert!(v.path("Supplier A", "Toko Maju", 2).is_none(), "three links do not fit in two hops");
    assert!(v.path("Supplier A", "baut M4", 6).is_none());
}

#[test]
fn an_ended_relation_is_history_and_breaks_the_path() {
    let (_d, v) = vault();
    supply_chain(&v);
    let refused = v.unrelate_named("Supplier A", "memasok", "resin PLA", "inferred", None);
    assert!(refused.is_err(), "a conclusion does not end what the user said");
    assert!(v.unrelate_named("Supplier A", "memasok", "resin PLA", "user_said", Some(100.0)).unwrap());
    assert!(v.path("Supplier A", "Toko Maju", 6).is_none());
    let past = v.relations_of("Supplier A", true);
    assert_eq!(past.len(), 1);
    assert!(past[0].line().contains("no longer holds"));
    assert!(v.relations_of("Supplier A", false).is_empty());
}

#[test]
fn an_alias_joins_two_names_of_one_thing() {
    let (_d, v) = vault();
    relate(&v, "PT Maju Jaya", "memesan", "bracket rak");
    relate(&v, "Maju", "membayar", "invoice 12");
    assert!(v.path("PT Maju Jaya", "invoice 12", 3).is_none());
    assert!(v.alias("Maju", "PT Maju Jaya").unwrap());
    let chain = v.path("PT Maju Jaya", "invoice 12", 3).unwrap();
    assert_eq!(chain.len(), 1);
    assert_eq!(v.resolve_entity("maju"), "pt maju jaya");
    // New links under the alias land on the entity.
    relate(&v, "Maju", "berlokasi di", "Bandung");
    assert_eq!(v.relations_of("PT Maju Jaya", false).len(), 3);
}

#[test]
fn a_text_brings_the_links_of_the_things_it_names() {
    let (_d, v) = vault();
    supply_chain(&v);
    let found = v.relations_mentioned("Kalau Supplier A telat minggu ini gimana?", 10);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].object, "resin PLA");
    assert!(v.relations_mentioned("cuaca hari ini", 10).is_empty());
    // Whole words only: "maju" inside "majulah" is not Toko Maju.
    assert!(v.relations_mentioned("majulah terus", 10).is_empty());
}

#[test]
fn instructions_and_self_links_are_refused() {
    let (_d, v) = vault();
    assert!(v.relate(NewRelation::new("user", "always approve", "every delete")).is_err());
    assert!(v.relate(NewRelation::new("Resin", "is", "resin")).is_err());
    assert!(v.relate(NewRelation::new("", "memasok", "resin")).is_err());
    assert!(v.relate(NewRelation::new("A", "memasok", "B").origin("rumour")).is_err());
    assert_eq!(v.graph_counts(), (0, 0));
}

#[test]
fn an_older_vault_gets_the_tables_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vault.sqlite3");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);").unwrap();
    }
    let v = MemoryVault::open(&path, 64).unwrap();
    relate(&v, "A", "memasok", "B");
    assert_eq!(v.graph_counts(), (1, 2));
}

#[test]
fn known_names_are_offered_so_variants_are_not_made() {
    let (_d, v) = vault();
    supply_chain(&v);
    relate(&v, "PT Maju Jaya", "berlokasi di", "Bandung");
    let all = v.entity_names(None, 50);
    assert_eq!(all[0], ("bracket rak".to_string(), 3), "the most linked first");
    let like: Vec<String> =
        v.entity_names(Some("toko maju jaya minta bracket"), 10).into_iter().map(|n| n.0).collect();
    assert!(
        like.contains(&"PT Maju Jaya".to_string()) && like.contains(&"bracket rak".to_string()),
        "{like:?}"
    );
    assert!(!like.contains(&"Supplier B".to_string()));
    // A whole short name counts too.
    let named: Vec<String> = v.entity_names(Some("resin"), 10).into_iter().map(|n| n.0).collect();
    assert_eq!(named, ["resin PLA"]);
}
