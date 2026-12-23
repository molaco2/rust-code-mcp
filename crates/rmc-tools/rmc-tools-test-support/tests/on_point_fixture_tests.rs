//! Tests of the fixture-copy cleanup of `on_point_fixture.rs` (slice 1a, step 0).

use super::*;

#[test]
fn a_copy_folder_name_gives_its_process_id() {
    assert_eq!(
        copy_folder_pid("shared-682171-1795706383445732476"),
        Some(682171)
    );
    assert_eq!(
        copy_folder_pid("copy-a-726602-1795708162753818431"),
        Some(726602)
    );
    assert_eq!(copy_folder_pid("shared-682171"), None);
    assert_eq!(copy_folder_pid("shared-x-17957"), None);
    assert_eq!(copy_folder_pid("shared-1-17957x"), None);
    assert_eq!(copy_folder_pid("sh ared-1-17957"), None);
    assert_eq!(copy_folder_pid("-1-17957"), None);
}

#[test]
fn only_a_harness_copy_of_an_ended_process_is_finished() {
    // u32::MAX is above every Linux pid limit, so no process has it.
    let ended = u32::MAX;
    let root = copies_root();
    let copy = root.join(format!("unit-{ended}-1"));
    let foreign = root.join(format!("unit-{ended}-2"));
    let own = root.join(format!("unit-{}-3", std::process::id()));
    for folder in [&copy, &foreign, &own] {
        std::fs::create_dir_all(folder.join("workspace")).expect("create a test copy");
    }
    std::fs::create_dir_all(copy.join("artifacts")).expect("create the artifact folder");
    std::fs::write(copy.join(COPY_MARKER), "0").expect("write the marker");
    std::fs::write(foreign.join("notes.txt"), "not a copy").expect("write a foreign file");

    let finished = [&copy, &foreign, &own].map(|folder| is_finished_harness_copy(folder));
    for folder in [&copy, &foreign, &own] {
        std::fs::remove_dir_all(folder).expect("remove the test copy");
    }
    assert_eq!(finished, [true, false, false]);
}
