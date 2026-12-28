use std::time::{Duration, SystemTime};

use super::*;

fn version(id: &str, version: &str) -> Tool {
    Tool {
        version: version.into(),
        ..tool(id)
    }
}

fn later() -> SystemTime {
    SystemTime::now() + Duration::from_secs(2 * 60 * 60)
}

fn tree(store: &UserStore, id: &str, label: &str) -> PathBuf {
    store.sealed_tree(&version(id, label)).unwrap().unwrap()
}

fn env_dir(store: &UserStore, env: &EnvKey) -> PathBuf {
    store.root().join("envs").join(env.as_str())
}

fn age(path: &Path, by: Duration) {
    let time = SystemTime::now() - by;
    fs::File::open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(time))
        .unwrap();
}

/// Three generations of one tool, newest last.
fn generations(store: &UserStore, repo: &Path, staged: &Cell<usize>) -> [Ensured; 3] {
    ["1.0.0", "2.0.0", "3.0.0"].map(|label| ensure(store, repo, &[version("node", label)], staged))
}

#[test]
fn a_replaced_generation_keeps_its_environment_and_trees() {
    let f = fixture();
    let staged = Cell::new(0);
    let [one, two, three] = generations(&f.store, repo().path(), &staged);
    assert_eq!(staged.get(), 3);
    let oldest = tree(&f.store, "node", "1.0.0");
    let kept = tree(&f.store, "node", "2.0.0");
    let newest = tree(&f.store, "node", "3.0.0");
    let reclaimed = f.store.reclaim(&Live::of([three.env]), later()).unwrap();
    assert_eq!(
        reclaimed,
        Reclaimed {
            trees: 1,
            envs: 1,
            staging: 0,
        }
    );
    assert!(!oldest.exists());
    assert!(kept.exists() && newest.exists());
    assert!(!env_dir(&f.store, &one.env).exists());
    assert!(env_dir(&f.store, &two.env).exists());
}

#[test]
fn a_tree_a_live_environment_names_is_never_removed() {
    let f = fixture();
    let staged = Cell::new(0);
    let [one, _two, three] = generations(&f.store, repo().path(), &staged);
    let reclaimed = f
        .store
        .reclaim(&Live::of([one.env.clone(), three.env]), later())
        .unwrap();
    assert_eq!(reclaimed.trees, 0);
    assert!(tree(&f.store, "node", "1.0.0").exists());
    assert!(env_dir(&f.store, &one.env).exists());
}

#[test]
fn an_environment_older_than_the_previous_generation_is_removed() {
    let f = fixture();
    let staged = Cell::new(0);
    let [one, two, three] = generations(&f.store, repo().path(), &staged);
    f.store
        .reclaim(&Live::of([three.env.clone()]), later())
        .unwrap();
    assert!(!env_dir(&f.store, &one.env).exists());
    assert!(env_dir(&f.store, &two.env).exists());
    assert!(env_dir(&f.store, &three.env).exists());
}

#[test]
fn nothing_from_the_last_hour_is_removed() {
    let f = fixture();
    let staged = Cell::new(0);
    let [one, two, three] = generations(&f.store, repo().path(), &staged);
    let reclaimed = f
        .store
        .reclaim(&Live::of([three.env.clone()]), SystemTime::now())
        .unwrap();
    assert_eq!(reclaimed, Reclaimed::default());
    for env in [&one.env, &two.env, &three.env] {
        assert!(env_dir(&f.store, env).exists());
    }
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        assert!(tree(&f.store, "node", version).exists());
    }
}

#[test]
fn stale_staging_is_removed_and_repositories_are_kept() {
    let f = fixture();
    let staged = Cell::new(0);
    let ensured = ensure(
        &f.store,
        repo().path(),
        &[version("node", "1.0.0")],
        &staged,
    );
    fs::create_dir(f.store.root().join("tmp/old")).unwrap();
    fs::create_dir(f.store.root().join("repos/x")).unwrap();
    let reclaimed = f
        .store
        .reclaim(
            &Live::of([ensured.env]),
            SystemTime::now() + Duration::from_secs(25 * 60 * 60),
        )
        .unwrap();
    assert_eq!(reclaimed.staging, 1);
    assert_eq!(fs::read_dir(f.store.root().join("tmp")).unwrap().count(), 0);
    assert!(f.store.root().join("repos/x").exists());
}

#[test]
fn a_young_environment_keeps_the_old_tree_it_names() {
    let f = fixture();
    let staged = Cell::new(0);
    let one = ensure(
        &f.store,
        repo().path(),
        &[version("node", "1.0.0")],
        &staged,
    );
    let first = tree(&f.store, "node", "1.0.0");
    age(
        &env_dir(&f.store, &one.env),
        Duration::from_secs(2 * 60 * 60),
    );
    age(first.parent().unwrap(), Duration::from_secs(2 * 60 * 60));
    // A second environment names the aged tree without being the generation
    // this round keeps.
    let two = ensure(
        &f.store,
        repo().path(),
        &[version("node", "1.0.0"), tool("pnpm")],
        &staged,
    );
    let three = ensure(
        &f.store,
        repo().path(),
        &[version("node", "2.0.0")],
        &staged,
    );
    let four = ensure(
        &f.store,
        repo().path(),
        &[version("node", "3.0.0")],
        &staged,
    );
    f.store
        .reclaim(&Live::of([four.env]), SystemTime::now())
        .unwrap();
    assert!(first.exists());
    assert!(env_dir(&f.store, &two.env).exists());
    assert!(!env_dir(&f.store, &one.env).exists());
    assert!(env_dir(&f.store, &three.env).exists());
}

#[test]
fn an_unreadable_live_environment_seal_removes_nothing() {
    let f = fixture();
    let staged = Cell::new(0);
    let [one, two, _three] = generations(&f.store, repo().path(), &staged);
    fs::write(env_dir(&f.store, &one.env).join("seal.json"), b"{").unwrap();
    assert!(f.store.reclaim(&Live::of([one.env]), later()).is_err());
    assert!(tree(&f.store, "node", "2.0.0").exists());
    assert!(env_dir(&f.store, &two.env).exists());
}

#[test]
fn an_unreadable_replaced_environment_seal_removes_nothing() {
    let f = fixture();
    let staged = Cell::new(0);
    let [_one, two, three] = generations(&f.store, repo().path(), &staged);
    fs::write(env_dir(&f.store, &two.env).join("seal.json"), b"{").unwrap();
    assert!(f.store.reclaim(&Live::of([three.env]), later()).is_err());
    assert!(tree(&f.store, "node", "1.0.0").exists());
}
