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
    let json = all.disks[0].to_json();
    assert_eq!(json.get("outcome").and_then(Json::as_str), Some("stopped"));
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
fn what_an_earlier_prune_left_goes_too_on_both_disks() {
    let w = World::new();
    let (mounted, external, local) = both(&w);
    for root in [&external, &local] {
        fs::create_dir_all(root.join(format!("{ASIDE}go-build-1/00"))).unwrap();
    }
    let all = run(&w.ctx_with(&mounted), None, false, &|_| Ok(true)).unwrap();
    assert!(all.complete(), "{all:?}");
    assert!(no_leftovers(&external) && no_leftovers(&local));
}

#[test]
fn a_tool_folder_that_appears_during_the_question_stays_and_the_rest_goes() {
    let w = World::new();
    let (mounted, _, local) = both(&w);
    let ask = |_: &[Cleared]| {
        fs::create_dir_all(local.join("uv/x")).unwrap();
        Ok(true)
    };
    let all = run(&w.ctx_with(&mounted), Some(Disk::Local), false, &ask).unwrap();
    assert!(empty(&local) && local.join("uv/x").exists(), "{all:?}");
    assert!(!all.disks[0].declined && all.disks[0].freed() > 0);
}

#[test]
fn links_swapped_in_during_the_question_lead_nowhere() {
    use std::os::unix::fs::symlink;
    let w = World::new();
    let (mounted, external, _) = both(&w);
    let ctx = w.ctx_with(&mounted);
    let precious = w.paths.home().join("precious");
    for tool in ["go-build", "go-mod", "cargo-build"] {
        fs::create_dir_all(precious.join(tool)).unwrap();
        fs::write(precious.join(tool).join("f"), "x").unwrap();
    }
    let named_so = precious.join(format!("{ASIDE}go-build-1/f"));
    fs::create_dir_all(&named_so).unwrap();
    let whole = || {
        ["go-build", "go-mod", "cargo-build"]
            .iter()
            .all(|t| precious.join(t).join("f").exists())
            && named_so.exists()
    };
    // Where a tool's folder is to go.
    let to = external.join(format!("{ASIDE}go-build-{}", w.sys.own_pid.get()));
    symlink(precious.join("go-build"), &to).unwrap();
    let all = run(&ctx, Some(Disk::External), false, &|_| Ok(true)).unwrap();
    assert!(!all.complete() && whole(), "{all:?}");
    assert!(external.join("go-build/00/a").exists());
    fs::remove_file(&to).unwrap();
    // The folder all of them are in.
    let moved = external.with_file_name("moved");
    let ask = |_: &[Cleared]| {
        fs::rename(&external, &moved).unwrap();
        symlink(&precious, &external).unwrap();
        Ok(true)
    };
    let all = run(&ctx, Some(Disk::External), false, &ask).unwrap();
    assert!(!all.complete() && whole(), "{all:?}");
}

#[test]
fn a_disk_that_takes_the_place_during_the_last_look_loses_nothing() {
    let w = World::new();
    let (mounted, external, _) = both(&w);
    let mount = mounted.0.clone();
    let ask = |_: &[Cleared]| {
        let mount = mount.clone();
        let swap = move |sys: &crate::testutil::FakeSys| {
            sys.uuids.borrow_mut().insert(mount, "V".into());
        };
        *w.sys.on_lsof.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(swap)));
        Ok(true)
    };
    let all = run(&w.ctx_with(&mounted), Some(Disk::External), false, &ask).unwrap();
    let why = all.disks[0].stopped.as_ref().unwrap();
    assert!(why.contains("no longer attached"), "{why}");
    assert!(full(&external));
}

#[test]
fn a_cache_that_holds_a_vms_disk_stays_and_the_rest_goes() {
    // What moves into the other disk's Go cache, with a link left behind.
    for moved in [
        "tart",
        "tart/vms",
        "tart/vms/base",
        "tart/vms/base/disk.img",
    ] {
        let w = World::new();
        let (mounted, external, local) = both(&w);
        let name = Path::new(moved).file_name().unwrap();
        for (from, to) in [(&external, &local), (&local, &external)] {
            fs::create_dir_all(to.join("go-build/vm")).unwrap();
            let to = to.join("go-build/vm").join(name);
            fs::rename(from.join(moved), &to).unwrap();
            std::os::unix::fs::symlink(&to, from.join(moved)).unwrap();
        }
        let all = run(&w.ctx_with(&mounted), None, false, &|_| Ok(true)).unwrap();
        let told = all.lines().join("\n");
        assert_eq!(told.matches("holds a VM's disk image").count(), 2, "{told}");
        for root in [&external, &local] {
            assert!(root.join("tart/vms/base/disk.img").exists(), "{told}");
            assert!(root.join("go-build/00/a").exists(), "{told}");
            assert!(!root.join("go-mod/x@v1").exists(), "{told}");
        }
    }
}

#[test]
fn a_vm_moved_into_a_cache_while_asked_is_not_deleted() {
    let w = World::new();
    let (mounted, external, _) = both(&w);
    let ask = |_: &[Cleared]| {
        let vm = external.join("go-build/vm");
        fs::rename(external.join("tart/vms/base"), vm).unwrap();
        Ok(true)
    };
    let all = run(&w.ctx_with(&mounted), Some(Disk::External), false, &ask).unwrap();
    let (kept, why) = &all.disks[0].failed[0];
    assert!(why.contains("holds a VM's disk image"), "{why}");
    assert!(kept.join("vm/disk.img").exists(), "{all:?}");
    // It stays there for the next prune too.
    let all = run(&w.ctx_with(&mounted), Some(Disk::External), false, &|_| {
        Ok(true)
    })
    .unwrap();
    assert!(!all.complete() && kept.join("vm/disk.img").exists());
}

#[test]
fn a_vm_moved_into_the_local_cache_during_the_last_look_is_not_deleted() {
    // Listed on the way down, and inside what is removed whole.
    for to in ["go-build/vm", "go-build/00/a/b/vm"] {
        let w = World::new();
        let (mounted, _, local) = both(&w);
        fs::remove_file(local.join("go-build/00/a")).unwrap();
        let (from, vm) = (local.join("tart/vms/base"), local.join(to));
        fs::write(from.join("config.json"), "{}").unwrap();
        let ask = |_: &[Cleared]| {
            let (from, vm) = (from.clone(), vm.clone());
            let hook = move |_: &crate::testutil::FakeSys| {
                fs::create_dir_all(vm.parent().unwrap()).unwrap();
                fs::rename(from, vm).unwrap();
            };
            *w.sys.on_lsof.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(hook)));
            Ok(true)
        };
        let all = run(&w.ctx_with(&mounted), Some(Disk::Local), false, &ask).unwrap();
        assert!(!all.complete(), "{all:?}");
        assert!(all.lines().join(" ").contains("holds a VM's disk image"));
        assert!(vm.join("disk.img").exists() && vm.join("config.json").exists());
        assert!(!local.join("go-mod/x@v1").exists());
    }
}

/// `both` with `go-tmp` set up as well: a work folder on each disk, and on
/// the volume a bridge to another local one.
fn with_go_tmp(w: &World) -> (Mounted, PathBuf, PathBuf) {
    let (mounted, external, local) = both(w);
    let mut state = State::load(&RealFs, &w.paths).unwrap().unwrap();
    let record = state.tools["go-build"].clone();
    state.tools.insert("go-tmp".into(), record);
    state.save(&RealFs, &w.paths).unwrap();
    let work = "go-tmp/go-build1/b001";
    for dir in [
        external.join(work),
        local.join(work),
        local.join("go-tmp/go-build2/b001"),
    ] {
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("x.test"), "x").unwrap();
    }
    let name = "go-tmp/go-build2";
    std::os::unix::fs::symlink(local.join(name), external.join(name)).unwrap();
    (mounted, external, local)
}

#[test]
fn go_tmp_is_emptied_but_stays_and_a_bridge_is_not_followed() {
    // On the disk in use and on the other one.
    for on_volume in [true, false] {
        let w = World::new();
        let (mounted, external, local) = with_go_tmp(&w);
        if !on_volume {
            RealFs.replace_symlink(&local, &w.paths.link()).unwrap();
            // As a clean eject leaves it.
            fs::remove_file(switch::dirty_flag(&mounted.0)).unwrap();
        }
        let ctx = w.ctx_with(&mounted);
        let entries = |root: &Path| fs::read_dir(root.join("go-tmp")).unwrap().count();
        let all = run(&ctx, Some(Disk::External), false, &|_| Ok(true)).unwrap();
        assert!(all.complete(), "{all:?}");
        assert_eq!(entries(&external), 0);
        assert!(no_leftovers(&external));
        assert!(local.join("go-tmp/go-build2/b001/x.test").exists());
        let all = run(&ctx, Some(Disk::Local), false, &|_| Ok(true)).unwrap();
        assert!(all.complete(), "{all:?}");
        assert_eq!(entries(&local), 0);
        assert!(no_leftovers(&local));
    }
}

#[test]
fn the_work_folders_of_a_running_go_command_stay() {
    let w = World::new();
    let (mounted, external, local) = with_go_tmp(&w);
    let ctx = w.ctx_with(&mounted);
    run_go(&w);
    // It started before the link moved onto the volume: it works in the
    // local folder, through the bridge, with nothing open between two steps.
    w.sys.table.borrow_mut().push(crate::sys::ProcInfo {
        pid: 6,
        ppid: 1,
        uid: 501,
        started_at: 1,
        path: "/usr/local/go/bin/go".into(),
    });
    // Nor once no Go tool is set up any more: the command keeps its path.
    for disabled in [false, true] {
        let mut state = State::load(&RealFs, &w.paths).unwrap().unwrap();
        state
            .tools
            .retain(|id, _| !disabled || !id.starts_with("go-"));
        state.save(&RealFs, &w.paths).unwrap();
        let all = run(&ctx, None, false, &never).unwrap();
        assert!(all.disks.iter().all(Cleared::refused), "{all:?}");
    }
    for root in [&external, &local] {
        assert!(root.join("go-tmp/go-build1/b001/x.test").exists());
    }
    assert!(external.join("go-tmp/go-build2/b001/x.test").exists());
}

#[test]
fn a_file_named_go_tmp_makes_no_go_command_count() {
    let w = World::new();
    let (mounted, external, _) = both(&w);
    let mut state = State::load(&RealFs, &w.paths).unwrap().unwrap();
    state.tools.retain(|id, _| !id.starts_with("go-"));
    state.save(&RealFs, &w.paths).unwrap();
    fs::write(external.join("go-tmp"), "x").unwrap();
    run_go(&w);
    let ctx = w.ctx_with(&mounted);
    let all = run(&ctx, Some(Disk::External), false, &|_| Ok(true)).unwrap();
    assert!(all.complete() && empty(&external), "{all:?}");
}

#[test]
fn a_stale_prune_leaves_go_tmp_alone() {
    let w = World::new();
    let (mounted, external, local) = with_go_tmp(&w);
    let ages = crate::prune::Ages::same(0);
    let p = crate::prune::run(&w.ctx_with(&mounted), None, ages, false).unwrap();
    // It did run on both: the Cargo folder on each went.
    assert!(p.complete() && p.removed.len() == 2, "{p:?}");
    for root in [&external, &local] {
        assert!(root.join("go-tmp/go-build1/b001/x.test").exists());
    }
    assert!(external.join("go-tmp/go-build2/b001/x.test").exists());
}
