use super::stage::{already_staged, dir_size, path_tag, stage_id, stage_into, temp_dir};
use super::*;
#[test]
fn docker_options_precede_the_image() {
    let args = ["-v", "/tmp/x:/data", "--read-only", "sh", "-c", "echo hi"].map(String::from);
    let (options, command) = split_docker_args(&args);
    assert_eq!(options, ["-v", "/tmp/x:/data", "--read-only"]);
    assert_eq!(command, ["sh", "-c", "echo hi"]);
    let plain = ["sleep", "30"].map(String::from);
    assert_eq!(split_docker_args(&plain), (vec![], plain.to_vec()));
    let missing = ["--mount"].map(String::from);
    assert_eq!(split_docker_args(&missing).0, ["--mount"]);
    // Network options stay options, in both spellings, so they precede
    // the image instead of becoming its command.
    let network = ["--net", "host", "sleep", "30"].map(String::from);
    assert_eq!(split_docker_args(&network).0, ["--net", "host"]);
    let attached = ["--net=host", "sleep", "30"].map(String::from);
    assert_eq!(split_docker_args(&attached).0, ["--net=host"]);
    let labelled = ["--label=a=b", "true"].map(String::from);
    assert_eq!(split_docker_args(&labelled).0, ["--label=a=b"]);
}

use super::*;
use std::{
    env,
    os::unix::fs::MetadataExt,
    time::{SystemTime, UNIX_EPOCH},
};

fn temp_home(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        env::temp_dir().join(format!("kiln-share-{}-{label}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o777
}

#[test]
fn rejects_relative_home_and_ancestors() {
    let home = temp_home("validate");
    let project = home.join("project");
    fs::create_dir_all(&project).unwrap();
    assert!(validate_source(project.to_str().unwrap(), &home).is_ok());

    for bad in ["", "relative", "./project", "~/project"] {
        assert!(validate_source(bad, &home).is_err(), "{bad:?}");
    }
    assert!(validate_source(home.to_str().unwrap(), &home).is_err());
    assert!(validate_source(home.parent().unwrap().to_str().unwrap(), &home).is_err());
    assert!(validate_source("/", &home).is_err());
    assert!(validate_source("/Volumes", &home).is_err());
    assert!(validate_source(home.join("missing").to_str().unwrap(), &home).is_err());
    // A link to the home root is the home root after canonicalization.
    let link = home.join("link-home");
    std::os::unix::fs::symlink(&home, &link).unwrap();
    assert!(validate_source(link.to_str().unwrap(), &home).is_err());

    let kiln = home.join(".kiln");
    fs::create_dir_all(kiln.join("shares")).unwrap();
    assert!(validate_source(kiln.join("shares").to_str().unwrap(), &home).is_err());
    assert!(validate_source(format!("{}\n", project.display()).as_str(), &home).is_err());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn staging_copies_privately_and_reuses_one_id() {
    let home = temp_home("stage");
    let source = home.join("project");
    fs::create_dir_all(source.join("sub")).unwrap();
    fs::write(source.join("hello.txt"), "hello\n").unwrap();
    fs::write(source.join("sub/run.sh"), "#!/bin/sh\n").unwrap();

    let staged = stage_in(source.to_str().unwrap(), &home).unwrap();
    // Identical content reuses the exact path and is not rewritten.
    assert_eq!(staged, stage_in(source.to_str().unwrap(), &home).unwrap());
    assert_eq!(staged.parent(), Some(shares_root(&home).as_path()));
    assert_eq!(mode(&shares_root(&home)), 0o700);
    assert_eq!(mode(&staged), 0o700);
    assert_eq!(mode(&staged.join("sub")), 0o700);
    assert_eq!(mode(&staged.join("hello.txt")), 0o600);
    assert_eq!(mode(&staged.join("sub/run.sh")), 0o600);
    assert_eq!(
        fs::read_to_string(staged.join("hello.txt")).unwrap(),
        "hello\n"
    );

    // Any content change publishes a new path and leaves the old tree
    // intact, so a guest that cached the old path can never see new data
    // through it (and never misses it either).
    fs::write(source.join("hello.txt"), "world\n").unwrap();
    let restaged = stage_in(source.to_str().unwrap(), &home).unwrap();
    assert_ne!(restaged, staged);
    assert_eq!(
        fs::read_to_string(staged.join("hello.txt")).unwrap(),
        "hello\n"
    );
    assert_eq!(
        fs::read_to_string(restaged.join("hello.txt")).unwrap(),
        "world\n"
    );
    // Going back to the old content returns the old, still valid path.
    fs::write(source.join("hello.txt"), "hello\n").unwrap();
    assert_eq!(stage_in(source.to_str().unwrap(), &home).unwrap(), staged);

    // A single file is staged as a private file too.
    let file = home.join("one.txt");
    fs::write(&file, "one").unwrap();
    let staged_file = stage_in(file.to_str().unwrap(), &home).unwrap();
    assert!(staged_file.is_file());
    assert_eq!(mode(&staged_file), 0o600);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn staging_rejects_escaping_links_but_keeps_internal_ones() {
    let home = temp_home("links");
    let source = home.join("project");
    let outside = home.join("outside");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("marker"), "secret").unwrap();
    fs::write(source.join("inside.txt"), "inside").unwrap();
    std::os::unix::fs::symlink(source.join("inside.txt"), source.join("inner")).unwrap();
    assert!(stage_in(source.to_str().unwrap(), &home).is_ok());

    std::os::unix::fs::symlink(outside.join("marker"), source.join("escape")).unwrap();
    assert!(stage_in(source.to_str().unwrap(), &home).is_err());
    // A dangling link is rejected too: its target cannot be proven safe.
    fs::remove_file(source.join("escape")).unwrap();
    std::os::unix::fs::symlink("missing", source.join("dangling")).unwrap();
    assert!(stage_in(source.to_str().unwrap(), &home).is_err());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn clean_removes_only_kiln_owned_staged_entries() {
    let home = temp_home("clean");
    let source = home.join("project");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("a.txt"), "hello world").unwrap();
    let staged = stage_in(source.to_str().unwrap(), &home).unwrap();
    assert!(staged.exists());
    let root = shares_root(&home);
    fs::write(root.join(".tmp-999-1"), "scratch").unwrap();
    fs::write(root.join("not-kiln.txt"), "keep me").unwrap();

    let (entries, bytes) = clean(&home).unwrap();
    assert_eq!(entries, 2);
    assert!(bytes >= 11);
    assert!(!staged.exists());
    assert!(!root.join(".tmp-999-1").exists());
    assert_eq!(
        fs::read_to_string(root.join("not-kiln.txt")).unwrap(),
        "keep me"
    );
    // Re-staging recreates the exact immutable path on demand.
    assert_eq!(stage_in(source.to_str().unwrap(), &home).unwrap(), staged);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn guest_paths_stay_under_the_export_root() {
    let home = temp_home("guest");
    let staged = shares_root(&home).join("abc");
    assert_eq!(guest_path(&staged, &home).unwrap(), "/mnt/kiln/abc");
    assert!(guest_path(Path::new("/tmp/elsewhere"), &home).is_err());
    assert!(guest_path(&shares_root(&home), &home).is_err());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn volume_and_mount_rewrites() {
    let home = temp_home("rewrite");
    let project = home.join("project");
    fs::create_dir_all(&project).unwrap();
    let source = project.to_str().unwrap();
    let guest = guest_path(&stage_in(source, &home).unwrap(), &home).unwrap();

    let mut mounts = Mounts::default();
    assert_eq!(
        rewrite_volume(&format!("{source}:/workspace:ro"), &home, &mut mounts).unwrap(),
        format!("{guest}:/workspace:ro")
    );
    assert_eq!(
        rewrite_volume("cache:/data", &home, &mut mounts).unwrap(),
        "cache:/data"
    );
    assert_eq!(
        rewrite_volume("/anonymous", &home, &mut mounts).unwrap(),
        "/anonymous"
    );
    for bad in ["./project:/w", "../project:/w", "~/project:/w"] {
        assert!(rewrite_volume(bad, &home, &mut mounts).is_err(), "{bad}");
    }
    assert!(rewrite_volume("relative/path:/w", &home, &mut mounts).is_err());
    assert_eq!(
        mounts,
        Mounts {
            read_only: true,
            read_write: false
        }
    );

    let args: Vec<String> = [
        "-e",
        "A=B",
        "-v",
        &format!("{source}:/workspace:ro"),
        "--mount",
        "type=bind,source=$SRC,target=/data,readonly",
    ]
    .iter()
    .map(|value| value.replace("$SRC", source))
    .collect();
    let (rewritten, mounts) = rewrite_args(&args, &home).unwrap();
    assert!(mounts.read_only);
    assert_eq!(&rewritten[..2], ["-e", "A=B"]);
    assert_eq!(rewritten[3], format!("{guest}:/workspace:ro"));
    assert_eq!(
        rewritten[5],
        format!("type=bind,source={guest},target=/data,readonly")
    );

    let (volume_mount, mounts) = rewrite_args(
        &[
            "--mount".to_owned(),
            "type=volume,source=cache,target=/data".to_owned(),
        ],
        &home,
    )
    .unwrap();
    assert!(!mounts.any());
    assert_eq!(volume_mount[1], "type=volume,source=cache,target=/data");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn rw_share_maps_live_but_ro_stays_staged() {
    let home = temp_home("rw-live");
    let root = home.join("live");
    fs::create_dir_all(root.join("app")).unwrap();
    fs::create_dir_all(home.join(".kiln")).unwrap();
    fs::write(
        home.join(".kiln/vm.json"),
        format!(r#"{{"shareRw":"{}"}}"#, root.display()),
    )
    .unwrap();
    let source = root.join("app");
    let source = source.to_str().unwrap();

    let mut mounts = Mounts::default();
    assert_eq!(
        rewrite_volume(&format!("{source}:/w"), &home, &mut mounts).unwrap(),
        format!("{RW_GUEST_ROOT}/app:/w")
    );
    assert_eq!(
        mounts,
        Mounts {
            read_only: false,
            read_write: true
        }
    );

    // An explicit read-only request never gets the live export.
    let mut mounts = Mounts::default();
    let ro = rewrite_volume(&format!("{source}:/w:ro"), &home, &mut mounts).unwrap();
    assert!(!ro.starts_with(RW_GUEST_ROOT), "{ro}");
    assert_eq!(
        mounts,
        Mounts {
            read_only: true,
            read_write: false
        }
    );

    let mut mounts = Mounts::default();
    let mount = rewrite_mount(
        &format!("type=bind,source={source},target=/data,readonly"),
        &home,
        &mut mounts,
    )
    .unwrap();
    assert!(!mount.contains(RW_GUEST_ROOT), "{mount}");
    assert_eq!(
        mounts,
        Mounts {
            read_only: true,
            read_write: false
        }
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn multiple_live_roots_get_distinct_guest_mounts() {
    let home = temp_home("rw-multiple");
    let first = home.join("projects");
    let second = home.join("datasets");
    fs::create_dir_all(first.join("app")).unwrap();
    fs::create_dir_all(second.join("shared")).unwrap();
    fs::create_dir_all(home.join(".kiln")).unwrap();
    fs::write(
        home.join(".kiln/vm.json"),
        format!(
            r#"{{"shareRw":"{}","shareRws":["{}"]}}"#,
            first.display(),
            second.display()
        ),
    )
    .unwrap();

    let source = second.join("shared").to_str().unwrap().to_owned();
    let roots = vm::configured_rw_shares(&home).unwrap();
    let mut mounts = Mounts::default();
    assert_eq!(
        rewrite_volume(&format!("{source}:/data"), &home, &mut mounts).unwrap(),
        format!("{}/shared:/data", roots[1].guest_root)
    );
    assert!(mounts.read_write);
    let script = mount_preamble(mounts, &roots);
    assert!(script.contains("kiln-rw /mnt/kiln-rw"));
    assert!(script.contains(&format!("{} {}", roots[1].tag, roots[1].guest_root)));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn mount_options_are_read_only_and_shell_safe() {
    let script = MOUNT_SCRIPT;
    for option in [
        "trans=virtio",
        "version=9p2000.L",
        "ro",
        "cache=fscache",
        "msize=1048576",
        "access=any",
        "kiln /mnt/kiln",
    ] {
        assert!(script.contains(option), "{option} missing");
    }
    // It is embedded in a single-quoted remote command.
    assert!(!script.contains('\''));
}

#[test]
fn ids_are_stable_and_distinct() {
    let a = Path::new("/Users/me/a");
    let b = Path::new("/Users/me/b");
    assert_eq!(path_tag(a), path_tag(a));
    assert_ne!(path_tag(a), path_tag(b));
    assert_eq!(stage_id(a, 1), stage_id(a, 1));
    assert_ne!(stage_id(a, 1), stage_id(a, 2));
    assert_ne!(stage_id(a, 1), stage_id(b, 1));
    assert_eq!(stage_id(a, 1).len(), 32);
}

#[test]
fn same_size_content_changes_get_a_new_path() {
    let home = temp_home("content");
    let source = home.join("project");
    fs::create_dir_all(&source).unwrap();
    let file = source.join("data.bin");
    fs::write(&file, b"AAAA").unwrap();
    let first = stage_in(source.to_str().unwrap(), &home).unwrap();

    // Rewriting identical bytes changes the mtime but not the content.
    fs::write(&file, b"AAAA").unwrap();
    assert_eq!(stage_in(source.to_str().unwrap(), &home).unwrap(), first);

    // Same length, different bytes: metadata alone could not tell these
    // apart, the content digest does.
    fs::write(&file, b"BBBB").unwrap();
    let second = stage_in(source.to_str().unwrap(), &home).unwrap();
    assert_ne!(second, first);
    assert_eq!(fs::read(second.join("data.bin")).unwrap(), b"BBBB");
    assert_eq!(fs::read(first.join("data.bin")).unwrap(), b"AAAA");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn unchanged_restage_hits_probe_and_leaves_tree_untouched() {
    let home = temp_home("probe-hit");
    let source = home.join("project");
    fs::create_dir_all(source.join("sub")).unwrap();
    fs::write(source.join("hello.txt"), "hello\n").unwrap();
    fs::write(source.join("sub/run.sh"), "#!/bin/sh\n").unwrap();
    let canonical = fs::canonicalize(&source).unwrap();
    let root = shares_root(&home);

    // Nothing published yet: the probe misses and the copy runs.
    assert_eq!(already_staged(&canonical, &root).unwrap(), None);
    let staged = stage_in(source.to_str().unwrap(), &home).unwrap();
    let dir_meta = fs::metadata(&staged).unwrap();
    let file_meta = fs::metadata(staged.join("hello.txt")).unwrap();

    // The probe now names the published tree, so re-staging returns it
    // without rewriting a byte of it (same inode and mtime).
    assert_eq!(
        already_staged(&canonical, &root).unwrap(),
        Some(staged.clone())
    );
    assert_eq!(stage_in(source.to_str().unwrap(), &home).unwrap(), staged);
    assert_eq!(fs::metadata(&staged).unwrap().ino(), dir_meta.ino());
    let restaged_file = fs::metadata(staged.join("hello.txt")).unwrap();
    assert_eq!(restaged_file.ino(), file_meta.ino());
    assert_eq!(
        (restaged_file.mtime(), restaged_file.mtime_nsec()),
        (file_meta.mtime(), file_meta.mtime_nsec())
    );

    // A single file probes the same way.
    let file = home.join("one.txt");
    fs::write(&file, "one").unwrap();
    let staged_file = stage_in(file.to_str().unwrap(), &home).unwrap();
    let file_canonical = fs::canonicalize(&file).unwrap();
    assert_eq!(
        already_staged(&file_canonical, &root).unwrap(),
        Some(staged_file)
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn restaging_detects_layout_changes() {
    let home = temp_home("probe-layout");
    let source = home.join("project");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("a.txt"), "a").unwrap();
    let canonical = fs::canonicalize(&source).unwrap();
    let root = shares_root(&home);
    let first = stage_in(source.to_str().unwrap(), &home).unwrap();
    assert_eq!(
        already_staged(&canonical, &root).unwrap(),
        Some(first.clone())
    );

    // Added entry.
    fs::write(source.join("b.txt"), "b").unwrap();
    assert_eq!(already_staged(&canonical, &root).unwrap(), None);
    let second = stage_in(source.to_str().unwrap(), &home).unwrap();
    assert_ne!(second, first);
    assert_eq!(fs::read_to_string(second.join("b.txt")).unwrap(), "b");

    // Renamed entry, same bytes.
    fs::rename(source.join("b.txt"), source.join("c.txt")).unwrap();
    let third = stage_in(source.to_str().unwrap(), &home).unwrap();
    assert_ne!(third, second);
    assert!(third.join("c.txt").exists());
    assert!(!third.join("b.txt").exists());

    // A file replaced by a directory of the same name.
    fs::remove_file(source.join("c.txt")).unwrap();
    fs::create_dir(source.join("c.txt")).unwrap();
    fs::write(source.join("c.txt/inner"), "inner").unwrap();
    let fourth = stage_in(source.to_str().unwrap(), &home).unwrap();
    assert_ne!(fourth, third);
    assert!(fourth.join("c.txt").is_dir());

    // A retargeted internal link.
    std::os::unix::fs::symlink("a.txt", source.join("link")).unwrap();
    let fifth = stage_in(source.to_str().unwrap(), &home).unwrap();
    fs::remove_file(source.join("link")).unwrap();
    std::os::unix::fs::symlink("c.txt/inner", source.join("link")).unwrap();
    let sixth = stage_in(source.to_str().unwrap(), &home).unwrap();
    assert_ne!(sixth, fifth);
    assert_eq!(already_staged(&canonical, &root).unwrap(), Some(sixth));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn restaging_still_rejects_escaping_links() {
    let home = temp_home("probe-escape");
    let source = home.join("project");
    let outside = home.join("outside");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("marker"), "secret").unwrap();
    fs::write(source.join("inside.txt"), "inside").unwrap();
    assert!(stage_in(source.to_str().unwrap(), &home).is_ok());

    // The fast path must not hand back the cached tree once the source
    // grows a link out of it.
    std::os::unix::fs::symlink(outside.join("marker"), source.join("escape")).unwrap();
    assert!(stage_in(source.to_str().unwrap(), &home).is_err());
    let _ = fs::remove_dir_all(&home);
}
