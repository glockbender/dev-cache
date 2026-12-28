use std::fs;

use super::*;
use crate::prune::tests::{World, with_volume};

fn on(ctx: &Ctx<'_>) {
    assert!(set(ctx, true).unwrap().on);
}

#[test]
fn it_is_off_until_turned_on_and_a_damaged_file_is_off() {
    let w = World::new();
    let (mounted, _) = with_volume(&w);
    let ctx = w.ctx_with(&mounted);
    start_if_due(&ctx);
    assert_eq!(w.sys.cleanings.get(), 0);
    assert_eq!(Cleaning::load(&ctx).line(0), None);
    on(&ctx);
    fs::write(w.paths.cleaning_file(), "{").unwrap();
    start_if_due(&ctx);
    assert_eq!(w.sys.cleanings.get(), 0);
    let bare = World::new();
    assert!(set(&bare.ctx_with(&crate::fs::RealFs), true).is_err());
}

#[test]
fn a_pass_starts_once_a_day() {
    let w = World::new();
    let (mounted, _) = with_volume(&w);
    let ctx = w.ctx_with(&mounted);
    on(&ctx);
    let start = w.sys.now.get();
    for (after, passes) in [(0, 1), (60, 1), (EVERY - 1, 1), (EVERY, 2)] {
        w.sys
            .now
            .set(start + Duration::from_secs(u64::try_from(after).unwrap()));
        start_if_due(&ctx);
        assert_eq!(w.sys.cleanings.get(), passes, "after {after} s");
    }
    // The clock was set back.
    w.sys.now.set(start);
    start_if_due(&ctx);
    assert_eq!(w.sys.cleanings.get(), 3);
    set(&ctx, false).unwrap();
    w.sys.now.set(start + Duration::from_hours(100));
    start_if_due(&ctx);
    assert_eq!(w.sys.cleanings.get(), 3);
}

#[test]
fn a_pass_removes_what_is_stale_and_says_so_in_status() {
    let w = World::new();
    let (mounted, external) = with_volume(&w);
    let ctx = w.ctx_with(&mounted);
    on(&ctx);
    start_if_due(&ctx);
    let now = events::secs(w.sys.now.get());
    let line = || Cleaning::load(&ctx).line(now).unwrap();
    assert!(line().ends_with("a pass runs now"), "{}", line());
    let late = Cleaning::load(&ctx).line(now + 3600).unwrap();
    assert!(late.ends_with("did not finish"), "{late}");
    pass(&ctx).unwrap();
    assert!(fs::read_dir(&external).unwrap().next().is_none());
    assert!(line().contains("freed 20 B in 2 folders"), "{}", line());
    assert!(w.sys.notifications.borrow().is_empty());
}

#[test]
fn a_pass_does_nothing_once_off_or_beside_another() {
    let w = World::new();
    let (mounted, external) = with_volume(&w);
    let ctx = w.ctx_with(&mounted);
    pass(&ctx).unwrap();
    on(&ctx);
    let held = alone(&w.paths).unwrap();
    pass(&ctx).unwrap();
    assert!(fs::read_dir(&external).unwrap().next().is_some());
    drop(held);
    pass(&ctx).unwrap();
    assert!(fs::read_dir(&external).unwrap().next().is_none());
}

#[test]
fn it_tells_of_little_space_and_of_the_third_failure_in_a_row() {
    let w = World::new();
    let (mounted, _) = with_volume(&w);
    let ctx = w.ctx_with(&mounted);
    on(&ctx);
    w.sys.free.set(Some(100 << 30));
    pass(&ctx).unwrap();
    let told = w.sys.notifications.borrow_mut().pop().unwrap().1;
    assert!(
        told.starts_with("Only 100.0 GiB free on devcache"),
        "{told}"
    );
    // A failing `df` is only logged.
    w.sys.free.set(None);
    crate::prune::tests::old_folders(&w);
    *w.sys.table_error.borrow_mut() = Some("ps: cannot run".into());
    let mut told = Vec::new();
    for _ in 0..4 {
        pass(&ctx).unwrap();
        told.push(w.sys.notifications.borrow_mut().drain(..).count());
    }
    assert_eq!(told, [0, 0, 1, 0]);
    assert_eq!(Cleaning::load(&ctx).failures, 4);
}

#[test]
fn passes_that_never_end_are_told_of_once() {
    let w = World::new();
    let (mounted, _) = with_volume(&w);
    let ctx = w.ctx_with(&mounted);
    on(&ctx);
    let mut told = Vec::new();
    for _ in 0..5 {
        start_if_due(&ctx);
        told.push(w.sys.notifications.borrow_mut().drain(..).count());
        w.sys.now.set(w.sys.now.get() + Duration::from_hours(24));
    }
    assert_eq!(told, [0, 0, 0, 1, 0]);
    pass(&ctx).unwrap();
    assert_eq!(Cleaning::load(&ctx).failures, 0);
}

#[test]
fn without_access_a_pass_leaves_the_volume_alone_and_cleans_the_local_folder() {
    let w = World::new();
    let (mounted, external) = with_volume(&w);
    let ctx = w.ctx_with(&mounted);
    on(&ctx);
    assert!(access::record_needed(&ctx).unwrap());
    assert_ne!(access::gate(&ctx), Gate::Open);
    w.sys.free.set(Some(1 << 30));
    pass(&ctx).unwrap();
    assert!(fs::read_dir(&external).unwrap().next().is_some());
    let local = w.paths.local_target().join("cargo-build");
    assert!(fs::read_dir(&local).unwrap().next().is_none());
    assert!(w.sys.notifications.borrow().is_empty());
}

#[test]
fn a_failure_says_why() {
    let w = World::new();
    let (mounted, _) = with_volume(&w);
    let ctx = w.ctx_with(&mounted);
    on(&ctx);
    *w.sys.table_error.borrow_mut() = Some("ps: cannot run".into());
    pass(&ctx).unwrap();
    let text = Cleaning::load(&ctx).text.unwrap();
    assert!(text.contains("ps: cannot run"), "{text}");
}

#[test]
fn off_is_written_also_over_a_file_that_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let w = World::new();
    let (mounted, _) = with_volume(&w);
    let ctx = w.ctx_with(&mounted);
    on(&ctx);
    let file = w.paths.cleaning_file();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(!set(&ctx, false).unwrap().on);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!Cleaning::load(&ctx).on);
    start_if_due(&ctx);
    assert_eq!(w.sys.cleanings.get(), 0);
}
