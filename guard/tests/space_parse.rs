use oxidepm_adapter_guard::config::Config;

const UUID: &str = "00000000-0000-4000-8000-000000000001";
const CONFIG: &str = "[mounts]\nbuild = '/mnt/build'\n[space.build]\nmount = 'build'";

#[test]
fn names_missing_and_invalid_space_settings() {
    for (settings, expected) in [
        (CONFIG.to_owned(), "space.build.uuid is required"),
        (
            format!("{CONFIG}\nuuid = '../other'"),
            "space.build.uuid must be a filesystem UUID",
        ),
        (
            format!("{CONFIG}\nuuid = '{UUID}'\nmetadata_used_max_percent = 101"),
            "space.build.metadata_used_max_percent",
        ),
        (
            format!("[space.build]\nmount = 'unknown'\nuuid = '{UUID}'"),
            "space.build.mount needs a configured mount",
        ),
    ] {
        let error = Config::parse(&settings).unwrap_err().to_string();
        assert!(error.starts_with("E_GUARD_CONFIG_SPACE"), "{error}");
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn no_code_in_the_crate_can_spawn_a_process() {
    use std::fs;
    use std::path::{Path, PathBuf};

    let mut directories = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else if path.extension() == Some(Path::new("rs").as_os_str()) {
                let text = fs::read_to_string(&path).unwrap();
                for forbidden in ["std::process", "tokio::process"] {
                    assert!(
                        !text.contains(forbidden),
                        "{forbidden} in {}",
                        path.display()
                    );
                }
                assert!(
                    !text
                        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                        .any(|word| word == "Command"),
                    "Command in {}",
                    path.display()
                );
            }
        }
    }
}

use std::fs;
use std::path::{Path, PathBuf};

use oxidepm_adapter_guard::space::usage::{self, MountStats, ReadError};

fn sysfs_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sysfs")
}

const BTRFS: MountStats = MountStats {
    filesystem_type: 0x9123_683e,
    total_bytes: 636_737_290_240,
    free_bytes: 491_021_643_776,
};

fn copy_fixture() -> tempfile::TempDir {
    fn copy(from: &Path, to: &Path) {
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                fs::create_dir(&target).unwrap();
                copy(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let root = tempfile::tempdir().unwrap();
    copy(&sysfs_fixture(), root.path());
    root
}

fn allocation(root: &Path) -> PathBuf {
    root.join("fs/btrfs").join(UUID).join("allocation")
}

#[test]
fn reports_saved_device_and_chunk_counters() {
    let usage = usage::read(&sysfs_fixture(), UUID, BTRFS).unwrap();
    assert_eq!(usage.df_free_bytes, BTRFS.free_bytes);
    assert_eq!(usage.device_total_bytes, 1_000_204_886_016);
    assert_eq!(usage.allocated_bytes, 649_638_969_344);
    assert_eq!(usage.unallocated_bytes, 350_565_916_672);
    assert_eq!(usage.data_used_bytes, 496_280_489_984);
    assert_eq!(usage.metadata_used_bytes, 3_189_833_728);
    assert_eq!(usage.data_free_in_allocated_chunks_bytes, 140_456_800_256);
    assert_eq!(usage.metadata_free_bytes, 3_252_617_216);
    assert_eq!(usage.system_total_bytes, 8_388_608);
    assert_eq!(usage.system_used_bytes, 98_304);
    assert_eq!(usage.global_reserve_bytes, 536_870_912);
    assert_eq!(usage.data_profiles, ["single"]);
    assert_eq!(usage.metadata_profiles, ["dup"]);
    assert_eq!(usage.system_profiles, ["dup"]);
    assert!((usage.allocation_ratio - 1.0100295).abs() < 0.000_001);
    assert!(usage
        .data_free_explanation
        .contains("inside allocated data chunks"));
    assert!(!usage.uuid_unverified);
}

#[test]
fn missing_or_malformed_counter_makes_the_filesystem_unavailable() {
    let root = copy_fixture();
    let path = allocation(root.path()).join("system/bytes_reserved");
    for bad in ["1\n2\n", "+1\n", "-1\n", "1 2\n", "18446744073709551616\n"] {
        fs::write(&path, bad).unwrap();
        let Err(ReadError::Unavailable(reason)) = usage::read(root.path(), UUID, BTRFS) else {
            panic!("accepted {bad:?}");
        };
        assert!(reason.contains("bytes_reserved"), "{reason}");
    }
    fs::remove_file(path).unwrap();
    let Err(ReadError::Unavailable(reason)) = usage::read(root.path(), UUID, BTRFS) else {
        panic!("missing counter was accepted");
    };
    assert!(reason.contains("bytes_reserved"), "{reason}");
}

#[test]
fn mixed_and_parity_profiles_are_unsupported() {
    let root = copy_fixture();
    let mixed = allocation(root.path()).join("mixed");
    fs::create_dir(&mixed).unwrap();
    let Err(ReadError::Unsupported(reason)) = usage::read(root.path(), UUID, BTRFS) else {
        panic!("mixed layout was accepted");
    };
    assert!(reason.contains("mixed"), "{reason}");

    fs::remove_dir(&mixed).unwrap();
    fs::create_dir(allocation(root.path()).join("data/raid6")).unwrap();
    let Err(ReadError::Unsupported(reason)) = usage::read(root.path(), UUID, BTRFS) else {
        panic!("parity profile was accepted");
    };
    assert!(reason.contains("raid6"), "{reason}");
}

#[test]
fn a_missing_device_size_is_unsupported() {
    let root = copy_fixture();
    fs::remove_file(root.path().join("class/block/disk0/size")).unwrap();
    let Err(ReadError::Unsupported(reason)) = usage::read(root.path(), UUID, BTRFS) else {
        panic!("missing size was accepted");
    };
    assert!(reason.contains("disk0"), "{reason}");
}

#[test]
fn non_btrfs_mount_needs_no_sysfs() {
    let mount = MountStats {
        filesystem_type: 0x0102_1994,
        ..BTRFS
    };
    assert_eq!(
        usage::read(Path::new("/missing"), UUID, mount),
        Err(ReadError::NotBtrfs)
    );
}

#[test]
fn flags_uuid_when_mount_total_fails_the_cross_check() {
    let mount = MountStats {
        total_bytes: BTRFS.total_bytes - (1 << 20),
        ..BTRFS
    };
    assert!(
        !usage::read(&sysfs_fixture(), UUID, mount)
            .unwrap()
            .uuid_unverified
    );
    let mount = MountStats {
        total_bytes: mount.total_bytes - 1,
        ..BTRFS
    };
    assert!(
        usage::read(&sysfs_fixture(), UUID, mount)
            .unwrap()
            .uuid_unverified
    );
}

#[test]
fn low_unallocated_space_raises_the_alert_and_observes_dwell() {
    let root = copy_fixture();
    let block = root.path().join("class/block/disk0/size");
    fs::write(&block, "1268828160\n").unwrap();
    let usage = usage::read(root.path(), UUID, BTRFS).unwrap();
    assert_eq!(usage.unallocated_bytes, 1 << 20);
    assert_alert(&usage, "btrfs_unallocated_bytes.build");
    assert_eq!(
        oxidepm_adapter_guard::space::suggest::balance(Path::new("/mnt/build"), &usage, 5 << 30)
            .as_deref(),
        Some("btrfs balance start -dusage=10 /mnt/build")
    );
}

#[test]
fn high_metadata_usage_raises_the_alert() {
    let root = copy_fixture();
    let metadata = allocation(root.path()).join("metadata");
    fs::write(metadata.join("total_bytes"), "6442451000\n").unwrap();
    fs::write(metadata.join("bytes_used"), "5476083350\n").unwrap();
    fs::write(metadata.join("disk_total"), "12884902000\n").unwrap();
    fs::write(metadata.join("disk_used"), "10952166700\n").unwrap();
    let usage = usage::read(root.path(), UUID, BTRFS).unwrap();
    assert_eq!(usage.metadata_used_percent, 85.0);
    assert_alert(&usage, "btrfs_metadata_used_percent.build");
}

#[test]
fn suggests_balance_only_below_the_floor_and_above_ten_percent_chunk_slack() {
    use oxidepm_adapter_guard::space::suggest::balance;

    let mut usage = usage::read(&sysfs_fixture(), UUID, BTRFS).unwrap();
    let mount = Path::new("/mnt/owner's build");
    let floor = 5 << 30;
    usage.unallocated_bytes = floor;
    assert_eq!(balance(mount, &usage, floor), None);
    usage.unallocated_bytes -= 1;
    usage.data_total_bytes = 100;
    usage.data_free_in_allocated_chunks_bytes = 10;
    assert_eq!(balance(mount, &usage, floor), None);
    usage.data_free_in_allocated_chunks_bytes = 11;
    assert_eq!(
        balance(mount, &usage, floor).as_deref(),
        Some("btrfs balance start -dusage=10 '/mnt/owner'\\''s build'")
    );
}

fn assert_alert(usage: &usage::Usage, metric: &str) {
    use std::io;
    use std::time::{Duration, Instant};

    use oxidepm_adapter_guard::floors::{Evaluator, GuardLevel, Level, Snapshot};
    use oxidepm_adapter_guard::space::alerts;
    use oxidepm_adapter_guard::{Clock, Sample, Sampler};

    struct At(Instant);
    impl Clock for At {
        fn now(&self) -> Instant {
            self.0
        }
    }
    struct Readings(Sample);
    impl Sampler for Readings {
        fn sample(&self) -> io::Result<Sample> {
            Ok(self.0.clone())
        }
    }

    let config = Config::parse(&format!("{CONFIG}\nuuid = '{UUID}'")).unwrap();
    assert_eq!(config.space["build"].unallocated_min_bytes, 5 << 30);
    assert_eq!(config.space["build"].metadata_used_max_percent, 80.0);
    let started = Instant::now();
    let mut evaluator = Evaluator::new(&config, Snapshot::default(), &At(started)).unwrap();

    let mut readings = Sample::new();
    alerts::record(&mut readings, "build", usage);
    let readings = Readings(readings);
    assert!(evaluator.refresh(&At(started), &readings).is_empty());
    assert_eq!(evaluator.status().metrics[metric].level, Level::Warn);
    assert_eq!(evaluator.status().state, GuardLevel::Throttle);

    let at = |seconds| At(started + Duration::from_secs(seconds));
    assert!(evaluator.refresh(&at(29), &readings).is_empty());
    assert_eq!(evaluator.status().metrics[metric].level, Level::Warn);
    assert!(evaluator.refresh(&at(30), &readings).is_empty());
    assert_eq!(evaluator.status().metrics[metric].level, Level::Freeze);
    assert_eq!(evaluator.status().state, GuardLevel::Freeze);

    let mut normal = Sample::new();
    let normal_usage = usage::read(&sysfs_fixture(), UUID, BTRFS).unwrap();
    alerts::record(&mut normal, "build", &normal_usage);
    assert!(evaluator.refresh(&at(60), &Readings(normal)).is_empty());
    assert_eq!(evaluator.status().metrics[metric].level, Level::Warn);
}

#[test]
fn discovers_filesystems_with_labels_and_device_names() {
    let root = copy_fixture();
    fs::create_dir(root.path().join("fs/btrfs/features")).unwrap();
    let devices = root.path().join("fs/btrfs").join(UUID).join("devices");
    fs::write(devices.join("another-disk"), "").unwrap();
    let filesystems = usage::discover(root.path()).unwrap();
    assert_eq!(filesystems.len(), 1);
    assert_eq!(filesystems[0].uuid, UUID);
    assert_eq!(filesystems[0].label, "build");
    assert_eq!(filesystems[0].devices, ["another-disk", "disk0"]);
}

#[test]
fn a_degraded_filesystem_cannot_undercount_its_devices() {
    let root = copy_fixture();
    let device = root.path().join("fs/btrfs").join(UUID).join("devinfo/2");
    fs::create_dir(&device).unwrap();
    fs::write(device.join("missing"), "1\n").unwrap();
    let Err(ReadError::Unsupported(reason)) = usage::read(root.path(), UUID, BTRFS) else {
        panic!("a missing device was counted as zero bytes");
    };
    assert!(reason.contains("device"), "{reason}");
}

#[test]
fn available_space_report_preserves_counters_in_json() {
    use oxidepm_adapter_guard::space::Report;

    let report = Report {
        mount: PathBuf::from("/mnt/build"),
        uuid: UUID.into(),
        available: true,
        unsupported: false,
        reason: None,
        balance_suggestion: None,
        usage: Some(usage::read(&sysfs_fixture(), UUID, BTRFS).unwrap()),
    };
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["available"], true);
    assert_eq!(json["unallocated_bytes"], 350_565_916_672u64);
    assert_eq!(serde_json::from_value::<Report>(json).unwrap(), report);
}
