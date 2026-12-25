//! The block device behind a directory whose device number is in no line of
//! `/proc/diskstats` (Linux).
//!
//! Btrfs gives each subvolume a device number of its own, and overlayfs has one
//! for the whole mount. Neither is a block device, so the kernel is asked what
//! is below. The answer is `None` in every case of doubt: the counters of
//! another disk are worse than no counters.

use std::{
    fs::{self, File, Metadata},
    os::{fd::AsRawFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use super::{DiskCounters, diskstats_line, parse_diskstats};

/// Where the kernel lists the devices of each mounted btrfs filesystem.
const SYSFS_BTRFS: &str = "/sys/fs/btrfs";

/// The counters of the disk that takes the writes to `data_dir`.
///
/// The path goes to the kernel as it is. A canonical path can name another
/// directory: a mount can hide the one that `.` or `/proc/self/fd/9` means.
pub(super) fn disk_counters(data_dir: &str) -> Option<DiskCounters> {
    let diskstats = fs::read_to_string("/proc/diskstats").ok()?;
    let data_dir = Path::new(data_dir);
    disk_of(data_dir, &diskstats).or_else(|| {
        // An overlay writes to its upper directory. That one is never on an
        // overlay itself: the kernel refuses such a mount.
        let upper = upper_copy(data_dir, &mount_of(data_dir)?)?;
        disk_of(&upper, &diskstats)
    })
}

/// The disk whose device number is the one of `path` (the method of FDB), or
/// the only disk of its btrfs filesystem.
fn disk_of(path: &Path, diskstats: &str) -> Option<DiskCounters> {
    let (major, minor) = device_numbers(fs::metadata(path).ok()?.dev());
    parse_diskstats(diskstats, major, minor).or_else(|| {
        let filesystem = Path::new(SYSFS_BTRFS).join(btrfs_id(&File::open(path).ok()?)?);
        disk_named(&only_device(&filesystem)?, diskstats)
    })
}

/// Split a `dev_t` as glibc's `gnu_dev_major` and `gnu_dev_minor` do.
fn device_numbers(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major, minor)
}

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, PartialEq, Eq)]
struct Mount {
    /// The directory of the filesystem that is mounted.
    root: PathBuf,
    /// Where it is mounted.
    point: PathBuf,
    fs_type: String,
    /// The options of the filesystem, still escaped.
    options: String,
}

/// The mount that holds `path`. The kernel names it by its id, so bind mounts
/// and mounts that hide others need no guess from the path.
fn mount_of(path: &Path) -> Option<Mount> {
    let open = File::open(path).ok()?;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", open.as_raw_fd())).ok()?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"))?;
    // The path of any other mount may be no UTF-8.
    let mountinfo = fs::read("/proc/self/mountinfo").ok()?;
    parse_mountinfo(
        &String::from_utf8_lossy(&mountinfo),
        id.trim().parse().ok()?,
    )
}

/// Parse the `/proc/self/mountinfo` line of the mount `id`.
fn parse_mountinfo(text: &str, id: u64) -> Option<Mount> {
    let line = text.lines().find(|line| {
        let first = line.split(' ').next();
        first.and_then(|field| field.parse().ok()) == Some(id)
    })?;
    // id parent major:minor root point options [tag ..] - type source options
    let (mount, filesystem) = line.split_once(" - ")?;
    let mut mount = mount.split(' ').skip(3);
    let mut filesystem = filesystem.split(' ');
    Some(Mount {
        root: unescape(mount.next()?)?.into(),
        point: unescape(mount.next()?)?.into(),
        fs_type: filesystem.next()?.to_string(),
        // The source comes before the options. It is only a text of the program
        // that made the mount: its `/dev/sdb` can be another disk than ours.
        options: filesystem.nth(1)?.to_string(),
    })
}

/// Undo the escapes of the kernel: a backslash and three octal digits.
fn unescape(field: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(field.len());
    let mut parts = field.split('\\');
    bytes.extend_from_slice(parts.next()?.as_bytes());
    for part in parts {
        bytes.push(u8::from_str_radix(part.get(..3)?, 8).ok()?);
        bytes.extend_from_slice(&part.as_bytes()[3..]);
    }
    String::from_utf8(bytes).ok()
}

/// The id of the btrfs filesystem that holds `file`, as sysfs writes it. `None`
/// on another filesystem.
fn btrfs_id(file: &File) -> Option<String> {
    // `struct btrfs_ioctl_fs_info_args`: max_id, num_devices, fsid (16 bytes) ..
    type Info = [u64; 128];
    let mut info: Info = [0; 128];
    // SAFETY: `BTRFS_IOC_FS_INFO` writes at most the 1024 bytes of `info`,
    // and only btrfs answers it.
    let rc = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            libc::_IOR::<Info>(0x94, 31),
            &raw mut info,
        )
    };
    if rc != 0 {
        return None;
    }
    let [high, low] = [info[2], info[3]].map(|half| u64::from_be_bytes(half.to_ne_bytes()));
    Some(uuid(high, low))
}

/// Write a UUID the usual way, `8-4-4-4-12`.
fn uuid(high: u64, low: u64) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        high >> 32,
        (high >> 16) & 0xffff,
        high & 0xffff,
        low >> 48,
        low & 0xffff_ffff_ffff
    )
}

/// The device of the btrfs filesystem whose sysfs directory is `filesystem`,
/// if it has exactly one.
fn only_device(filesystem: &Path) -> Option<String> {
    let mut devices = fs::read_dir(filesystem.join("devices")).ok()?;
    let device = devices.next()?.ok()?.file_name().into_string().ok()?;
    devices.next().is_none().then_some(device)
}

/// The disk that the kernel names `device`.
fn disk_named(device: &str, diskstats: &str) -> Option<DiskCounters> {
    let disks = diskstats.lines().filter_map(diskstats_line);
    disks
        .map(|(_, disk)| disk)
        .find(|disk| disk.device == device)
}

/// The directory in the upper layer of the overlay `mount` that is `data_dir`.
/// `None` for another filesystem, and for a directory that only a lower layer
/// has: the first write in it makes the upper one.
///
/// The kernel gives the path of the layer as the program that mounted it saw
/// it. In a container that path is missing, or is something else, so it counts
/// only when both directories are the same one.
fn upper_copy(data_dir: &Path, mount: &Mount) -> Option<PathBuf> {
    if mount.fs_type != "overlay" {
        return None;
    }
    let upper = (mount.options.split(',')).find_map(|option| option.strip_prefix("upperdir="))?;
    let resolved = fs::canonicalize(data_dir).ok()?;
    let below = resolved.strip_prefix(&mount.point).ok()?;
    let root = mount.root.strip_prefix("/").ok()?;
    let upper = Path::new(&layer_path(&unescape(upper)?))
        .join(root)
        .join(below);
    // A file made between the two calls changes the times: look again.
    (0..3)
        .any(|_| {
            fs::metadata(data_dir)
                .and_then(|merged| Ok(is_same_directory(&merged, &fs::metadata(&upper)?)))
                .unwrap_or(false)
        })
        .then_some(upper)
}

/// The path of a layer, from the option of an overlay: a backslash there keeps
/// the character after it (`\\,`).
fn layer_path(option: &str) -> String {
    let mut path = String::with_capacity(option.len());
    let mut chars = option.chars();
    while let Some(char) = chars.next() {
        path.extend(if char == '\\' {
            chars.next()
        } else {
            Some(char)
        });
    }
    path
}

/// Whether an overlay shows `upper` as `merged`: it passes the times on to the
/// nanosecond. It does not always pass the inode number on.
fn is_same_directory(merged: &Metadata, upper: &Metadata) -> bool {
    let times = |at: &Metadata| (at.ctime(), at.ctime_nsec(), at.mtime(), at.mtime_nsec());
    upper.is_dir() && times(merged) == times(upper)
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::symlink,
        time::{Duration, SystemTime},
    };

    use super::*;

    const MOUNTINFO: &str = "\
29 1 254:0 / / rw,relatime - ext4 /dev/vda rw,discard
59 29 0:43 / /tmp/ov/m rw,relatime shared:7 master:1 - overlay overlay rw,lowerdir=/l,upperdir=/up\\040per,workdir=/w,uuid=on
61 29 0:45 /sub /mnt/my\\040data rw,relatime - btrfs /dev/loop0 rw,discard=async,subvolid=256,subvol=/sub
";

    const DISKSTATS: &str = "\
   7       0 loop0 55 0 2113 2 1 0 0 0 0 0 2 0 0 0 0 1 0
   7       1 loop1 56 0 2113 2 1 0 0 0 0 0 2 0 0 0 0 1 0
";

    #[test]
    fn mountinfo_selects_the_mount() {
        let btrfs = parse_mountinfo(MOUNTINFO, 61).expect("found");
        assert_eq!(btrfs.root, Path::new("/sub"));
        assert_eq!(btrfs.point, Path::new("/mnt/my data"));
        assert_eq!(btrfs.fs_type, "btrfs");
        assert_eq!(btrfs.options, "rw,discard=async,subvolid=256,subvol=/sub");
        // The optional fields before the dash do not move the others.
        let overlay = parse_mountinfo(MOUNTINFO, 59).expect("found");
        assert_eq!(overlay.fs_type, "overlay");
        assert_eq!(overlay.point, Path::new("/tmp/ov/m"));
        assert_eq!(parse_mountinfo(MOUNTINFO, 6), None);
        assert_eq!(parse_mountinfo("61 29 0:45 / /m rw", 61), None);
    }

    #[test]
    fn unescape_refuses_half_an_escape() {
        assert_eq!(unescape("a\\134b\\054").as_deref(), Some("a\\b,"));
        assert_eq!(unescape("a\\04"), None);
        assert_eq!(unescape("a\\xyz"), None);
        assert_eq!(unescape("a\\777"), None);
    }

    #[test]
    fn a_layer_keeps_the_characters_that_an_option_escapes() {
        let shown = unescape("/u\\134\\054p\\134:er").expect("octal");
        assert_eq!(layer_path(&shown), "/u,p:er");
        assert_eq!(layer_path("/plain"), "/plain");
        assert_eq!(layer_path("/a\\"), "/a");
    }

    #[test]
    fn a_disk_is_found_by_the_name_of_the_kernel() {
        assert_eq!(disk_named("loop1", DISKSTATS).expect("found").reads, 56);
        assert_eq!(disk_named("loop", DISKSTATS), None);
    }

    #[test]
    fn a_btrfs_id_is_written_as_sysfs_does() {
        let id = uuid(0xd912_2dbd_b754_4365, 0x0582_438c_7f35_2222);
        assert_eq!(id, "d9122dbd-b754-4365-0582-438c7f352222");
    }

    #[test]
    fn only_a_filesystem_with_one_device_has_a_disk() {
        let sysfs = tempfile::tempdir().expect("tempdir");
        for device in [
            "one/devices/sda",
            "two/devices/sdb",
            "two/devices/sdc",
            "no/devices",
        ] {
            fs::create_dir_all(sysfs.path().join(device)).expect("create");
        }
        let device_of = |id: &str| only_device(&sysfs.path().join(id));
        assert_eq!(device_of("one").as_deref(), Some("sda"));
        assert_eq!(device_of("two"), None);
        assert_eq!(device_of("no"), None);
        assert_eq!(device_of("missing"), None);
    }

    /// The path of an open directory leads to it, also when no name does: the
    /// answer is about the directory, not about a text.
    #[test]
    fn a_path_is_read_as_the_kernel_reads_it() {
        let parent = tempfile::tempdir().expect("tempdir");
        let path = parent.path().join("data");
        fs::create_dir(&path).expect("create");
        let device = |path: &str| disk_counters(path).map(|disk| disk.device);
        let named = device(path.to_str().expect("UTF-8"));
        let open = File::open(&path).expect("open");
        fs::remove_dir(&path).expect("remove");
        let by_number = device(&format!("/proc/self/fd/{}", open.as_raw_fd()));
        assert_eq!(by_number, named);
        let (major, minor) = device_numbers(open.metadata().expect("stat").dev());
        let diskstats = fs::read_to_string("/proc/diskstats").unwrap_or_default();
        if let Some(own) = parse_diskstats(&diskstats, major, minor) {
            assert_eq!(by_number, Some(own.device));
        }
    }

    /// Outside an overlay, a link stands for the layer: it shows the same
    /// directory under another path.
    #[test]
    fn an_upper_layer_counts_only_when_it_is_the_same_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |path: &str| dir.path().join(path);
        fs::create_dir_all(at("merged/data")).expect("create");
        fs::create_dir_all(at("other/sub/data")).expect("create");
        // Two directories made within one tick of the kernel have equal times.
        let other = File::open(at("other/sub/data")).expect("open");
        other
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .expect("set the time");
        fs::create_dir(at("upper")).expect("create");
        symlink(at("merged"), at("upper/sub")).expect("link");
        let upper_of = |upper: &str| {
            let mount = Mount {
                root: "/sub".into(),
                point: at("merged"),
                fs_type: "overlay".into(),
                options: format!("rw,lowerdir=/l,upperdir={},workdir=/w", at(upper).display()),
            };
            upper_copy(&at("merged/data"), &mount)
        };
        assert_eq!(upper_of("upper"), Some(at("upper/sub/data")));
        assert_eq!(upper_of("other"), None, "another directory");
        assert_eq!(upper_of("missing"), None, "the path of another namespace");
    }
}
