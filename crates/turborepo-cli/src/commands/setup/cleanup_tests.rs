use std::{
    collections::BTreeSet,
    time::{Duration, SystemTime},
};

use super::{
    shared_store::{change_node, env},
    *,
};

fn run(f: &mut Fixture) {
    let u = Upstream::new(f, false, None);
    assert_eq!(f.run(&u, FROZEN).unwrap(), 0);
}

fn node_key(f: &Fixture) -> String {
    Installed::open(&f.owned)
        .current()
        .unwrap()
        .unwrap()
        .tree("node")
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

fn user_store(f: &Fixture) -> turborepo_tool_install::UserStore {
    trust::user_store(Some(f.owned.home()), f.owned.root()).unwrap()
}

fn tree_keys(store: &turborepo_tool_install::UserStore) -> BTreeSet<String> {
    fs::read_dir(store.root().join("trees"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn future() -> SystemTime {
    SystemTime::now() + Duration::from_secs(48 * 60 * 60)
}

fn three_trees(f: &mut Fixture) -> (String, String, String) {
    run(f);
    let oldest = node_key(f);
    change_node(f);
    run(f);
    let kept = node_key(f);
    f.record_node("node-args", "exit 91");
    run(f);
    let newest = node_key(f);
    assert_ne!(oldest, kept);
    assert_ne!(kept, newest);
    (oldest, kept, newest)
}

#[test]
fn a_grown_run_reclaims_the_oldest_replaced_tree() {
    let mut f = Fixture::new();
    let (oldest, kept, newest) = three_trees(&mut f);
    let store = user_store(&f);
    super::super::cleanup::after_growth(
        &store,
        &BTreeSet::from(["node".to_string()]),
        false,
        future(),
    );
    let keys = tree_keys(&store);
    assert!(!keys.contains(&oldest), "{keys:?}");
    assert!(keys.contains(&kept) && keys.contains(&newest), "{keys:?}");
    assert_eq!(keys.len(), 3, "{keys:?}");
}

#[test]
fn a_warm_run_reclaims_nothing() {
    let mut f = Fixture::new();
    let (oldest, kept, newest) = three_trees(&mut f);
    let store = user_store(&f);
    super::super::cleanup::after_growth(&store, &BTreeSet::new(), false, future());
    let keys = tree_keys(&store);
    for key in [oldest, kept, newest] {
        assert!(keys.contains(&key), "{keys:?}");
    }
    assert_eq!(keys.len(), 4, "{keys:?}");
}

#[test]
fn an_offline_run_reclaims_nothing() {
    let mut f = Fixture::new();
    let (oldest, kept, newest) = three_trees(&mut f);
    let store = user_store(&f);
    super::super::cleanup::after_growth(
        &store,
        &BTreeSet::from(["node".to_string()]),
        true,
        future(),
    );
    let keys = tree_keys(&store);
    for key in [oldest, kept, newest] {
        assert!(keys.contains(&key), "{keys:?}");
    }
    assert_eq!(keys.len(), 4, "{keys:?}");
}

#[test]
fn a_deleted_repositorys_environment_is_reclaimed_and_its_state_survives() {
    let mut first = Fixture::new();
    let mut second = Fixture::new();
    change_node(&mut second);
    let store_path = first.owned.home().to_path_buf();
    // The second repository installs the oldest generation, so the first
    // repository's replaced one is newer and stays.
    let second_upstream = Upstream::new(&second, false, None);
    assert_eq!(
        second
            .run_with(second_upstream.origin(), &store_path, FROZEN)
            .unwrap(),
        0
    );
    let second_env = env(&store_path, &second).unwrap();
    let first_upstream = Upstream::new(&first, false, None);
    assert_eq!(first.run(&first_upstream, FROZEN).unwrap(), 0);
    let replaced_env = env(&store_path, &first).unwrap();
    assert_ne!(second_env, replaced_env);
    first.record_node("node-args", "exit 91");
    let first_upstream = Upstream::new(&first, false, None);
    assert_eq!(first.run(&first_upstream, FROZEN).unwrap(), 0);
    let first_env = env(&store_path, &first).unwrap();
    assert_ne!(replaced_env, first_env);
    assert_ne!(second_env, first_env);
    fs::remove_dir_all(second.owned.root()).unwrap();
    let store = user_store(&first);
    let live = trust::live(&store).unwrap();
    store.reclaim(&live, future()).unwrap();
    let envs = store.root().join("envs");
    assert!(!envs.join(&second_env).exists());
    assert!(envs.join(&replaced_env).exists());
    assert!(envs.join(&first_env).exists());
    assert_eq!(fs::read_dir(store.repos()).unwrap().count(), 2);
}

#[test]
fn two_setup_runs_keep_both_trees() {
    let mut f = Fixture::new();
    run(&mut f);
    let first = node_key(&f);
    let first_env = env(f.owned.home(), &f).unwrap();
    change_node(&mut f);
    run(&mut f);
    let second = node_key(&f);
    let second_env = env(f.owned.home(), &f).unwrap();
    assert_ne!(first, second);
    let store = user_store(&f);
    super::super::cleanup::after_growth(
        &store,
        &BTreeSet::from(["node".to_string()]),
        false,
        SystemTime::now(),
    );
    let keys = tree_keys(&store);
    assert!(keys.contains(&first) && keys.contains(&second), "{keys:?}");
    let envs = store.root().join("envs");
    assert!(envs.join(&first_env).exists() && envs.join(&second_env).exists());
}
