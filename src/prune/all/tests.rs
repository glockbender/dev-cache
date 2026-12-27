use std::cell::Cell;
use std::fs;

use super::*;
use crate::fs::{Fs as _, RealFs};
use crate::prune::tests::{World, with_volume};
use crate::state::{Previous, Status, ToolRecord};
use crate::sys::Proc;
use crate::testutil::Mounted;

/// Both disks set up, the link on the volume: a Go cache and a VM on each,
/// beside the Cargo folder `with_volume` makes.
fn both(w: &World) -> (Mounted, PathBuf, PathBuf) {
    let (mounted, cargo) = with_volume(w);
    let mut state = State::load(&RealFs, &w.paths).unwrap().unwrap();
    for id in ["go-build", "go-mod", "cargo-build", "tart"] {
        state.tools.insert(
            id.into(),
            ToolRecord {
                status: Status::Enabled,
                var: String::new(),
                previous: Previous::GoEnv { value: None },
                enabled_at: None,
            },
        );
    }
    state.save(&RealFs, &w.paths).unwrap();
    let external = cargo.parent().unwrap().to_path_buf();
    let local = w.paths.local_target();
    for root in [&external, &local] {
        for file in ["go-build/00/a", "go-mod/x@v1/f", "tart/vms/base/disk.img"] {
            let file = root.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, vec![1; 9000]).unwrap();
        }
    }
    (mounted, external, local)
}

fn never(_: &[Cleared]) -> Result<bool> {
    panic!("asked")
}

fn empty(root: &Path) -> bool {
    ["go-build", "go-mod", "cargo-build"]
        .iter()
        .all(|t| fs::read_dir(root.join(t)).unwrap().next().is_none())
}

fn full(root: &Path) -> bool {
    root.join("go-build/00/a").exists() && root.join("go-mod/x@v1/f").exists()
}

fn no_leftovers(root: &Path) -> bool {
    !fs::read_dir(root)
        .unwrap()
        .any(|e| super::super::is_aside(&e.unwrap().path()))
}

fn run_go(w: &World) {
    w.sys.procs.borrow_mut().push(Proc {
        pid: 6,
        name: "go".into(),
    });
}

#[test]
fn it_empties_both_disks_after_one_question_and_keeps_the_vms() {
    let w = World::new();
    let (mounted, external, local) = both(&w);
    let ctx = w.ctx_with(&mounted);
    let dry = run(&ctx, None, true, &never).unwrap();
    assert!(dry.disks.iter().all(|d| d.dry_run && d.sizes.len() == 3));
    assert!(full(&external) && full(&local));

    let asked = Cell::new(0);
    let ask = |disks: &[Cleared]| {
        asked.set(asked.get() + 1);
        assert_eq!(disks.len(), 2);
        Ok(true)
    };
    let all = run(&ctx, None, false, &ask).unwrap();
    assert_eq!(asked.get(), 1);
    assert!(all.complete(), "{all:?}");
    for root in [&external, &local] {
        assert!(empty(root) && no_leftovers(root), "{root:?}");
        assert!(root.join("tart/vms/base/disk.img").exists());
    }
    assert!(all.disks.iter().all(|d| d.freed() >= 18_000), "{all:?}");
    let lines = all.lines().join("\n");
    assert!(lines.contains("`tart delete` removes one"), "{lines}");
    let Some(Json::Arr(disks)) = all.to_json().get("disks").cloned() else {
        panic!("no disks");
    };
    assert_eq!(
        disks[1].get("outcome").and_then(Json::as_str),
        Some("pruned")
    );
}

#[test]
fn one_disk_alone_leaves_the_other() {
    for only in [Disk::Local, Disk::External] {
        let w = World::new();
        let (mounted, external, local) = both(&w);
        let all = run(&w.ctx_with(&mounted), Some(only), false, &|_| Ok(true)).unwrap();
        assert!(all.complete() && all.disks.len() == 1, "{all:?}");
        let (cleared, kept) = if only == Disk::Local {
            (&local, &external)
        } else {
            (&external, &local)
        };
        assert!(empty(cleared) && full(kept), "{only:?}");
    }
}

#[test]
fn a_no_deletes_nothing() {
    let w = World::new();
    let (mounted, external, local) = both(&w);
    let all = run(&w.ctx_with(&mounted), None, false, &|_| Ok(false)).unwrap();
    assert!(all.disks.iter().all(|d| d.declined));
    assert!(full(&external) && full(&local));
}

#[test]
fn the_disk_in_use_stays_and_the_other_goes() {
    let w = World::new();
    let (mounted, external, local) = both(&w);
    run_go(&w);
    let all = run(&w.ctx_with(&mounted), None, false, &|_| Ok(true)).unwrap();
    assert!(!all.complete());
    assert!(full(&external) && empty(&local));
    let lines = all.lines().join("\n");
    assert!(lines.contains("not pruned: go (6) run and use"), "{lines}");
    // Alone, it is refused without a question.
    let all = run(&w.ctx_with(&mounted), Some(Disk::External), false, &never).unwrap();
    assert!(all.disks[0].refused());
}

#[test]
fn open_files_keep_the_disk_but_a_vm_does_not() {
    let w = World::new();
    let (mounted, external, _) = both(&w);
    let ctx = w.ctx_with(&mounted);
    let hold = |file: &str, name: &str| {
        let proc = Proc {
            pid: 8,
            name: name.into(),
        };
        w.sys.procs.borrow_mut().push(proc.clone());
        w.sys.open.borrow_mut().push((external.join(file), proc));
    };
    hold("go-build/00/a", "server");
    let all = run(&ctx, Some(Disk::External), false, &never).unwrap();
    assert_eq!(all.disks[0].open_by.len(), 1);
    *w.sys.open_error.borrow_mut() = Some("lsof timed out".into());
    let all = run(&ctx, Some(Disk::External), false, &never).unwrap();
    assert!(all.disks[0].lsof_failed.is_some());
    *w.sys.open_error.borrow_mut() = None;
    w.sys.open.borrow_mut().clear();
    w.sys.procs.borrow_mut().clear();
    hold("tart/vms/base/disk.img", "tart");
    assert!(
        run(&ctx, Some(Disk::External), false, &|_| Ok(true))
            .unwrap()
            .complete()
    );
    assert!(empty(&external));
}

#[test]
fn what_starts_or_moves_while_the_question_is_open_keeps_the_disk() {
    let w = World::new();
    let (mounted, external, local) = both(&w);
    let ctx = w.ctx_with(&mounted);
    let ask = |_: &[Cleared]| {
        run_go(&w);
        Ok(true)
    };
    let all = run(&ctx, Some(Disk::External), false, &ask).unwrap();
    assert!(all.disks[0].refused() && full(&external), "{all:?}");
    w.sys.procs.borrow_mut().clear();
    let ask = |_: &[Cleared]| {
        RealFs.replace_symlink(&local, &w.paths.link()).unwrap();
        Ok(true)
    };
    let all = run(&ctx, None, false, &ask).unwrap();
    assert!(all.disks.iter().all(|d| d.stopped.is_some()), "{all:?}");
    assert!(full(&external) && full(&local));
}

#[test]
fn the_local_folder_in_use_is_emptied_the_same_way() {
    let w = World::new();
    let (mounted, _, local) = both(&w);
    fs::remove_dir_all(&mounted.0).unwrap();
    RealFs.replace_symlink(&local, &w.paths.link()).unwrap();
    let ctx = w.ctx_with(&RealFs);
    let err = run(&ctx, Some(Disk::External), false, &never).unwrap_err();
    assert!(err.message().starts_with("not pruned: "), "{err}");
    let all = run(&ctx, None, false, &|_| Ok(true)).unwrap();
    assert!(all.complete() && all.skipped.len() == 1, "{all:?}");
    assert!(empty(&local) && no_leftovers(&local));
}

#[test]
fn a_volume_that_waits_for_its_recovery_is_left_alone() {
    let w = World::new();
    let (mounted, external, local) = both(&w);
    w.sys.attachment.borrow_mut().as_mut().unwrap().since += 9;
    let ctx = w.ctx_with(&mounted);
    assert!(run(&ctx, Some(Disk::External), false, &never).is_err());
    let all = run(&ctx, None, false, &|_| Ok(true)).unwrap();
    assert!(all.skipped[0].contains("not recovered yet"), "{all:?}");
    assert!(full(&external), "{local:?}");
}

#[test]
fn a_deletion_stops_when_the_link_moves_and_the_next_prune_ends_it() {
    let w = World::new();
    let (mounted, external, local) = both(&w);
    let ctx = w.ctx_with(&mounted);
    let looks = Cell::new(0);
    let aside = external.join(format!("{ASIDE}go-build-1"));
    for n in 0..5 {
        fs::create_dir_all(aside.join(format!("0{n}/x"))).unwrap();
    }
    let twice = || {
        looks.set(looks.get() + 1);
        looks.get() < 3
    };
    assert!(!discard(&ctx, &aside, STEPS, &twice).unwrap());
    assert!(aside.exists());
    RealFs.replace_symlink(&local, &w.paths.link()).unwrap();
    assert!(!unmoved(&ctx, Disk::External, Some(&external)));
    RealFs.replace_symlink(&external, &w.paths.link()).unwrap();
    // The next stale prune, days later, with nothing else to remove.
    let p = super::super::run(&ctx, None, super::super::Ages::same(900), false).unwrap();
    assert!(p.complete() && p.removed.is_empty(), "{p:?}");
    assert!(no_leftovers(&external));
}
