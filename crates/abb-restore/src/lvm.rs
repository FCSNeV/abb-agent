//! LVM volume groups of a version, created again on the restored disks: the device spec gives
//! the volume group, its one PV and its logical volumes (names, UUIDs, sizes), not where the
//! extents were, so the logical volumes are laid out one after the other from the first extent.
//! The LVM tools do it (`pvcreate --restorefile`, `vgcfgrestore`), then the images of the logical
//! volumes are written into them.

use crate::local::LocalDisk;
use crate::plan::{Mode, Plan};
use crate::spec::{Partition, Version, VolumeGroup};
use std::path::{Path, PathBuf};
use std::process::Command;

const SECTOR: u64 = 512;

/// A volume group to create, on partition `part` of a disk of the version, restored to the local
/// disk `local`.
pub struct Target<'a> {
    pub vg: &'a VolumeGroup,
    pub part: &'a Partition,
    pub local: usize,
}

impl Target<'_> {
    pub fn pv_path(&self, locals: &[LocalDisk]) -> PathBuf {
        locals[self.local].partition_path(self.part.number)
    }
}

/// The volume groups an entire-device restore creates: those whose PV is on a restored disk.
pub fn targets<'a>(v: &'a Version, plan: &Plan) -> Vec<Target<'a>> {
    if plan.mode != Mode::Device {
        return Vec::new();
    }
    let mut out = Vec::new();
    for vg in &v.volume_groups {
        for (i, d) in v.disks.iter().enumerate() {
            let Some(local) = plan.disks.get(i).copied().flatten() else { continue };
            if let Some(part) = d.partitions.iter().find(|p| p.device == vg.pv_device) {
                out.push(Target { vg, part, local });
            }
        }
    }
    out
}

/// Why `plan` cannot restore the logical volumes it should, for [`Plan::check`].
pub fn check(v: &Version, plan: &Plan) -> Vec<String> {
    let mut out = Vec::new();
    match plan.mode {
        Mode::System => {
            for vg in v.volume_groups.iter().filter(|g| g.is_system()) {
                out.push(format!("/ is on LVM (volume group {}): restore the entire device", vg.name));
            }
        }
        Mode::Device => {
            for t in targets(v, plan) {
                if let Err(e) = layout(t.vg, t.part.length) {
                    out.push(e);
                }
            }
        }
        Mode::Volumes => {}
    }
    out
}

/// Where each logical volume goes on the PV: its first extent, from 0 in the order of the spec.
/// The PV's first extent is where it was (the spec gives the size from there to the end).
fn layout(vg: &VolumeGroup, part_len: u64) -> Result<(u64, Vec<u64>), String> {
    let e = vg.extent_size;
    let pe_start = part_len.checked_sub(vg.pv_size).filter(|s| s.is_multiple_of(SECTOR) && *s >= 2 * SECTOR + vg.mda_size.min(1 << 30));
    let pe_start = pe_start.ok_or_else(|| format!("volume group {}: PV size {} does not fit its partition ({part_len} bytes)", vg.name, vg.pv_size))?;
    if !e.is_multiple_of(SECTOR) {
        return Err(format!("volume group {}: extent size {e}", vg.name));
    }
    let pe_count = vg.pv_size / e;
    let mut next = 0;
    let mut starts = Vec::new();
    for lv in &vg.lvs {
        starts.push(next);
        next += lv.size / e;
    }
    if next > pe_count {
        return Err(format!("volume group {}: its logical volumes need {next} extents, the PV has {pe_count}", vg.name));
    }
    Ok((pe_start, starts))
}

/// The metadata of `vg` for `vgcfgrestore`, its PV on a partition of `part_len` bytes at `pv_path`.
pub fn metadata(vg: &VolumeGroup, pv_path: &Path, part_len: u64, now: u64) -> Result<String, String> {
    let (pe_start, starts) = layout(vg, part_len)?;
    let e = vg.extent_size;
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut t = format!(
        "{name} {{\nid = \"{id}\"\nseqno = 1\nformat = \"lvm2\"\nstatus = [\"RESIZEABLE\", \"READ\", \"WRITE\"]\nflags = []\n\
         extent_size = {es}\nmax_lv = 0\nmax_pv = 0\nmetadata_copies = 0\n\nphysical_volumes {{\n\npv0 {{\nid = \"{pv}\"\n\
         device = \"{dev}\"\n\nstatus = [\"ALLOCATABLE\"]\nflags = []\ndev_size = {ds}\npe_start = {ps}\npe_count = {pc}\n}}\n}}\n\n\
         logical_volumes {{\n",
        name = vg.name,
        id = q(&vg.uuid),
        es = e / SECTOR,
        pv = q(&vg.pv_uuid),
        dev = q(&pv_path.to_string_lossy()),
        ds = part_len / SECTOR,
        ps = pe_start / SECTOR,
        pc = vg.pv_size / e,
    );
    for (lv, start) in vg.lvs.iter().zip(starts) {
        t += &format!(
            "\n{name} {{\nid = \"{id}\"\nstatus = [\"READ\", \"WRITE\", \"VISIBLE\"]\nflags = []\ncreation_time = {now}\n\
             creation_host = \"abb-restore\"\nsegment_count = 1\n\nsegment1 {{\nstart_extent = 0\nextent_count = {n}\n\n\
             type = \"striped\"\nstripe_count = 1\n\nstripes = [\n\"pv0\", {start}\n]\n}}\n}}\n",
            name = lv.name,
            id = q(&lv.uuid),
            n = lv.size / e,
        );
    }
    t += &format!(
        "}}\n\n}}\n\ncontents = \"Text Format Volume Group\"\nversion = 1\n\ndescription = \"Created by abb-restore\"\n\n\
         creation_host = \"abb-restore\"\ncreation_time = {now}\n"
    );
    Ok(t)
}

fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd).args(args).output().map_err(|e| format!("{cmd}: {e} (the LVM tools are needed to restore LVM)"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err.lines().rfind(|l| !l.trim().is_empty() && !l.contains("WARNING")).unwrap_or("failed");
        return Err(format!("{cmd} {}: {}", args.join(" "), line.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Checks, before anything is written, that the LVM tools are there and that no volume group or
/// PV known to this system has the name or UUID of one to create (the original disk still
/// attached, or the rescue system's own).
pub fn preflight(targets: &[Target]) -> Result<(), String> {
    if targets.is_empty() {
        return Ok(());
    }
    let vgs = run("vgs", &["--noheadings", "-o", "vg_name,vg_uuid"])?;
    let pvs = run("pvs", &["--noheadings", "-o", "pv_name,pv_uuid"])?;
    for t in targets {
        for line in vgs.lines() {
            let mut w = line.split_whitespace();
            let (name, uuid) = (w.next().unwrap_or(""), w.next().unwrap_or(""));
            if name == t.vg.name || uuid == t.vg.uuid {
                return Err(format!(
                    "a volume group {name} ({uuid}) is already active here, with the name or UUID of the one to restore: detach the disk holding it (the original disk?), or deactivate it with `vgchange -an {name}`"
                ));
            }
        }
        if let Some(line) = pvs.lines().find(|l| l.split_whitespace().nth(1) == Some(t.vg.pv_uuid.as_str())) {
            return Err(format!("a PV with the UUID of the one to restore is here: {}: detach that disk", line.trim()));
        }
    }
    Ok(())
}

/// Creates the volume group of `t` on its restored partition and activates it.
pub fn create(t: &Target, locals: &[LocalDisk], now: u64) -> Result<(), String> {
    let pv = t.pv_path(locals);
    let text = metadata(t.vg, &pv, t.part.length, now)?;
    let file = std::env::temp_dir().join(format!("abb-restore-{}-{}.vg", t.vg.name, std::process::id()));
    std::fs::write(&file, text).map_err(|e| format!("{}: {e}", file.display()))?;
    let f = file.to_string_lossy().into_owned();
    let pv_s = pv.to_string_lossy().into_owned();
    let res = (|| {
        run("pvcreate", &["-ff", "-y", "--uuid", &t.vg.pv_uuid, "--restorefile", &f, &pv_s])?;
        run("vgcfgrestore", &["-f", &f, &t.vg.name])?;
        run("vgchange", &["-ay", &t.vg.name])?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&file);
    res
}

/// Device of a logical volume, once its volume group is active.
pub fn lv_path(vg: &VolumeGroup, lv: &str) -> PathBuf {
    Path::new("/dev").join(&vg.name).join(lv)
}

pub fn deactivate(vg: &VolumeGroup) -> Result<(), String> {
    run("vgchange", &["-an", &vg.name]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::tests::{lvm_doc, lvm_objects};

    fn version() -> Version {
        let doc = lvm_doc();
        let objects = lvm_objects();
        let vgs = crate::spec::volume_groups(&doc, &objects).unwrap();
        let disks = crate::spec::disks(&doc, &objects, &vgs).unwrap();
        Version { id: 1, time: 0, bootable: true, disks, volume_groups: vgs }
    }

    fn plan(mode: Mode, disks: Vec<Option<usize>>) -> Plan {
        Plan { mode, disks, volumes: vec![], grow: false, efi_fallback: false, exclude_subvolumes: vec![] }
    }

    /// The metadata given to `vgcfgrestore` is the volume group of the spec, with its UUIDs, the
    /// PV's first extent where it was, the LV from extent 0: read back by lvm-meta.
    #[test]
    fn metadata_describes_the_volume_group() {
        let v = version();
        let vg = &v.volume_groups[0];
        let part_len = v.disks[0].partitions[2].length;
        let text = metadata(vg, Path::new("/dev/vdb3"), part_len, 1700000000).unwrap();
        let back = lvm_meta::VolumeGroup::from_metadata(&lvm_meta::parse(text.as_bytes()).unwrap()).unwrap();
        back.check_supported().unwrap();
        assert_eq!((back.name.as_str(), back.id.as_str(), back.extent_size), ("ubuntu-vg", vg.uuid.as_str(), 4 << 20));
        let pv = &back.pvs[0];
        assert_eq!((pv.id.as_str(), pv.pe_start, pv.dev_size), (vg.pv_uuid.as_str(), 1 << 20, part_len));
        assert_eq!(pv.pe_count, vg.pv_size / (4 << 20));
        assert_eq!(pv.device_hint.as_deref(), Some("/dev/vdb3"));
        let lv = &back.lvs[0];
        assert_eq!((lv.name.as_str(), lv.id.as_str(), back.lv_size(lv)), ("ubuntu-lv", vg.lvs[0].uuid.as_str(), vg.lvs[0].size));
        assert_eq!(back.extents(lv).unwrap()[0].pv_offset, 1 << 20);
    }

    #[test]
    fn several_lvs_one_after_the_other() {
        let mut v = version();
        let vg = &mut v.volume_groups[0];
        let mut data = vg.lvs[0].clone();
        (data.name, data.uuid, data.size) = ("data".into(), "Dddddd-1111-2222-3333-4444-5555-dddddd".into(), 8 << 20);
        vg.lvs.push(data);
        let text = metadata(vg, Path::new("/dev/sda3"), v.disks[0].partitions[2].length, 0).unwrap();
        let back = lvm_meta::VolumeGroup::from_metadata(&lvm_meta::parse(text.as_bytes()).unwrap()).unwrap();
        back.check_supported().unwrap();
        let first = vg.lvs[0].size / (4 << 20);
        assert_eq!(back.extents(back.lv("data").unwrap()).unwrap()[0].pv_offset, (1 << 20) + first * (4 << 20));
        // More than the PV holds.
        vg.lvs[1].size = vg.pv_size;
        assert!(metadata(vg, Path::new("/dev/sda3"), v.disks[0].partitions[2].length, 0).unwrap_err().contains("extents"));
    }

    #[test]
    fn targets_and_checks() {
        let v = version();
        let t = targets(&v, &plan(Mode::Device, vec![Some(0)]));
        assert_eq!(t.len(), 1);
        assert_eq!((t[0].part.number, t[0].local), (3, 0));
        assert!(targets(&v, &plan(Mode::Device, vec![None])).is_empty());
        assert!(check(&v, &plan(Mode::Device, vec![Some(0)])).is_empty());
        // System volumes mode would leave / out: refused.
        assert!(check(&v, &plan(Mode::System, vec![Some(0)]))[0].contains("entire device"));
        // A PV that does not fit its partition.
        let mut bad = version();
        bad.volume_groups[0].pv_size = bad.disks[0].partitions[2].length + 1;
        assert!(check(&bad, &plan(Mode::Device, vec![Some(0)]))[0].contains("does not fit"));
    }

    /// Writes the metadata of the test version for a partition of `LVM_RESTORE_PART_LEN` bytes
    /// to `LVM_RESTORE_META`, for `tests/lvm.sh` to give to the LVM tools.
    #[test]
    #[ignore]
    fn metadata_to_file() {
        let (Ok(out), Ok(len)) = (std::env::var("LVM_RESTORE_META"), std::env::var("LVM_RESTORE_PART_LEN")) else { return };
        let mut v = version();
        let len: u64 = len.parse().unwrap();
        let vg = &mut v.volume_groups[0];
        // Sized for the test partition: a 100 MiB LV, the PV after 1 MiB.
        vg.pv_size = len - (1 << 20);
        vg.lvs[0].size = 100 << 20;
        let mut data = vg.lvs[0].clone();
        (data.name, data.uuid, data.size) = ("data".into(), "Dddddd-1111-2222-3333-4444-5555-dddddd".into(), 40 << 20);
        vg.lvs.push(data);
        let pv = std::env::var("LVM_RESTORE_PV").unwrap_or_default();
        std::fs::write(out, metadata(vg, Path::new(&pv), len, 1700000000).unwrap()).unwrap();
    }
}
