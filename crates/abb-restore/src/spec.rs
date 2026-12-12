//! What a backup version contains: the disks and partitions described by the device spec that
//! the agent uploaded, and where their images are on the server.

use crate::server::{array, int, string};
use abb_proto::Value;
use serde_json::Value as Json;

pub struct Task {
    pub device_id: u64,
    pub task_id: u64,
    pub task_name: String,
    pub host_name: String,
    pub os_name: String,
    /// Unix time of the latest version, 0 if none.
    pub latest: u64,
}

impl Task {
    pub fn from(v: &Value) -> Task {
        let dev = v.get("device_info").cloned().unwrap_or(Value::Null);
        let latest = v.get("latest_restore_point").map_or(0, |p| int(p, "time_start"));
        Task {
            device_id: int(&dev, "device_id"),
            task_id: int(v, "task_id"),
            task_name: string(v, "task_name"),
            host_name: string(&dev, "host_name"),
            os_name: string(&dev, "os_name"),
            latest,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Partition {
    pub number: u64,
    pub offset: u64,
    pub length: u64,
    /// Mount path, alias or device name: what to call it.
    pub label: String,
    pub mount_path: String,
    /// Device on the original machine, e.g. "/dev/sda2".
    pub device: String,
    pub fs: String,
    /// GPT attribute bits as the agent reports them: 9 EFI system partition, 65 BIOS boot.
    pub attribute: u64,
    /// Not backed up (unsupported or excluded): restored empty.
    pub excluded: bool,
}

impl Partition {
    pub fn is_esp(&self) -> bool {
        self.attribute == 9
    }

    pub fn is_bios_boot(&self) -> bool {
        self.attribute == 65
    }

    /// Needed to boot: boot partitions and the volumes holding `/` or `/boot`.
    pub fn is_system(&self) -> bool {
        self.is_esp()
            || self.is_bios_boot()
            || matches!(self.mount_path.as_str(), "/" | "/boot" | "/boot/efi" | "/efi")
    }
}

#[derive(Clone, Debug)]
pub struct Disk {
    pub number: u64,
    /// Path on the server, e.g. "ActiveBackup_2026-10-20_141125/sda.img".
    pub image_path: String,
    pub object_id: u64,
    pub size: u64,
    pub sector_size: u64,
    pub gpt: bool,
    pub partitions: Vec<Partition>,
}

impl Disk {
    pub fn name(&self) -> String {
        self.image_path.rsplit('/').next().unwrap_or("").trim_end_matches(".img").to_string()
    }
}

/// A logical volume of a [`VolumeGroup`], backed up as an image of its own (`<vg>=<lv>.img`).
#[derive(Clone, Debug)]
pub struct LogicalVolume {
    pub name: String,
    pub uuid: String,
    pub size: u64,
    pub fs: String,
    /// Mount path on the original machine, if the mount map has it.
    pub mount_path: String,
    /// Its image on the server: (path, object id); `None` if the version has none (left out).
    pub image: Option<(String, u64)>,
}

/// An LVM volume group with one PV, as the device spec describes it (`volume_groups`).
#[derive(Clone, Debug)]
pub struct VolumeGroup {
    pub name: String,
    pub uuid: String,
    pub extent_size: u64,
    pub mda_size: u64,
    /// Device of the PV on the original machine ("/dev/sda3"): the partition it was on.
    pub pv_device: String,
    pub pv_uuid: String,
    /// Bytes from the first extent to the end of the PV.
    pub pv_size: u64,
    pub lvs: Vec<LogicalVolume>,
}

impl VolumeGroup {
    /// Image name of one of its logical volumes, as the agents name it.
    pub fn image_name(&self, lv: &str) -> String {
        format!("{}={lv}.img", self.name)
    }

    /// Holds a volume needed to boot (`/` or `/boot`).
    pub fn is_system(&self) -> bool {
        self.lvs.iter().any(|l| matches!(l.mount_path.as_str(), "/" | "/boot"))
    }
}

pub struct Version {
    pub id: u64,
    pub time: u64,
    pub bootable: bool,
    pub disks: Vec<Disk>,
    pub volume_groups: Vec<VolumeGroup>,
}

impl Version {
    /// Builds the versions of a `list_task_version` reply. Versions whose device spec is
    /// missing or unreadable are left out.
    pub fn list(resp: &Value) -> Vec<Version> {
        let specs = resp.get("device_specs");
        let mut out = Vec::new();
        for v in array(resp, "versions") {
            let id = int(v, "version_id");
            let spec = specs.and_then(|s| s.get(&id.to_string())).and_then(|b| match b {
                Value::Buffer(b) | Value::String(b) => serde_json::from_slice::<Json>(b).ok(),
                _ => None,
            });
            let Some(spec) = spec else { continue };
            let objects: Vec<(String, u64, u64)> = array(v, "object_list")
                .iter()
                .map(|o| (string(o, "file_path"), int(o, "object_id"), int(o, "file_size")))
                .collect();
            let Some(volume_groups) = volume_groups(&spec, &objects) else { continue };
            if let Some(disks) = disks(&spec, &objects, &volume_groups) {
                let bootable = v.get("other_spec").is_none_or(|o| int(o, "is_bootable") == 1);
                out.push(Version { id, time: int(v, "time_start"), bootable, disks, volume_groups });
            }
        }
        out
    }
}

fn num(v: &Json) -> u64 {
    match v {
        Json::Number(n) => n.as_u64().unwrap_or(0),
        Json::String(s) => s.parse().unwrap_or(0),
        Json::Bool(b) => *b as u64,
        _ => 0,
    }
}

fn text(v: &Json) -> String {
    v.as_str().unwrap_or("").to_string()
}

/// Volume groups of a device spec file, with the images of their logical volumes. `None` if one
/// is not described well enough to be created again (one PV, sizes in whole extents).
pub(crate) fn volume_groups(doc: &Json, objects: &[(String, u64, u64)]) -> Option<Vec<VolumeGroup>> {
    let spec = &doc["device_spec"];
    let mut out = Vec::new();
    for g in spec["volume_groups"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let [pv] = g["physical_volumes"].as_array()?.as_slice() else { return None };
        let mut vg = VolumeGroup {
            name: text(&g["name"]),
            uuid: text(&g["uuid"]),
            extent_size: num(&g["extent_size"]),
            mda_size: num(&g["mda_size"]),
            pv_device: text(&pv["name"]),
            pv_uuid: text(&pv["uuid"]),
            pv_size: num(&pv["size"]),
            lvs: Vec::new(),
        };
        if vg.name.is_empty() || vg.extent_size == 0 || vg.pv_device.is_empty() {
            return None;
        }
        for l in g["logical_volumes"].as_array().map(Vec::as_slice).unwrap_or_default() {
            let name = text(&l["name"]);
            let image_name = vg.image_name(&name);
            let image = objects.iter().find(|(p, _, _)| p.rsplit('/').next() == Some(image_name.as_str())).map(|(p, o, _)| (p.clone(), *o));
            let mount_path = spec["mount_map"]
                .as_object()
                .and_then(|m| m.values().find(|e| text(&e["image_path"]) == image_name))
                .map(|e| text(&e["mount_path"]))
                .unwrap_or_default();
            let size = num(&l["size"]);
            if size == 0 || !size.is_multiple_of(vg.extent_size) {
                return None;
            }
            vg.lvs.push(LogicalVolume { name, uuid: text(&l["uuid"]), size, fs: text(&l["file_system"]), mount_path, image });
        }
        out.push(vg);
    }
    Some(out)
}

/// Disks of a device spec file. `objects` are (file path, object id, size) of the version's
/// images. The images of logical volumes are not disks (see [`volume_groups`]).
pub(crate) fn disks(doc: &Json, objects: &[(String, u64, u64)], vgs: &[VolumeGroup]) -> Option<Vec<Disk>> {
    let spec = &doc["device_spec"];
    let images = spec["images"].as_array()?;
    let layout = spec["disk_layout"].as_object()?;
    let lv_images: Vec<String> = vgs.iter().flat_map(|g| g.lvs.iter().map(|l| g.image_name(&l.name))).collect();
    let mut out = Vec::new();
    for (n, img) in images.iter().enumerate() {
        let name = text(&img["image_name"]);
        if lv_images.contains(&name) {
            continue;
        }
        let (path, object_id, size) = objects.iter().find(|(p, _, _)| p.rsplit('/').next() == Some(&name))?.clone();
        let parts = layout.get(&n.to_string()).and_then(Json::as_array).cloned().unwrap_or_default();
        let mut partitions: Vec<Partition> = parts
            .iter()
            .map(|p| {
                let mount_path = text(&p["mount_path"]);
                let alias = text(&p["alias_name"]);
                let device = text(&p["device_name"]);
                let attribute = num(&p["attribute"]);
                Partition {
                    number: num(&p["partition_number"]),
                    offset: num(&p["offset"]),
                    length: num(&p["length"]),
                    label: if !mount_path.is_empty() {
                        mount_path.clone()
                    } else if attribute == 9 {
                        "EFI system partition".into()
                    } else if attribute == 65 {
                        "BIOS boot partition".into()
                    } else if !alias.is_empty() {
                        alias
                    } else {
                        device.clone()
                    },
                    mount_path,
                    device,
                    fs: text(&p["file_system"]),
                    attribute,
                    excluded: p["is_excluded"].as_bool().unwrap_or(false),
                }
            })
            // An empty (or impossible) partition holds nothing to restore, and no partition table
            // can describe it.
            .filter(|p| p.length > 0 && p.offset.checked_add(p.length).is_some())
            .collect();
        partitions.sort_by_key(|p| p.offset);
        let sector_size = parts.first().map_or(512, |p| num(&p["bytes_per_sector"]).max(512));
        out.push(Disk {
            number: n as u64,
            image_path: path,
            object_id,
            size: size.max(num(&img["length"])),
            sector_size,
            gpt: doc["disk_images"]
                .as_array()
                .and_then(|a| a.iter().find(|d| text(&d["image_name"]) == name))
                .is_none_or(|d| !text(&d["disk_layout"]).eq_ignore_ascii_case("mbr")),
            partitions,
        });
    }
    out.sort_by_key(|d| d.name());
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A device spec as the official agent (and abb-agent) writes it for the default Ubuntu
    /// layout: the PV in the disk layout, the LV as an image of its own.
    pub(crate) fn lvm_doc() -> Json {
        serde_json::json!({
            "device_spec": {
                "images": [
                    {"image_name": "sda.img", "length": "42949672960"},
                    {"image_name": "ubuntu-vg=ubuntu-lv.img", "length": "20963131392"},
                ],
                "disk_layout": {"0": [
                    {"partition_number": 1, "offset": "1048576", "length": "1048576", "attribute": 65, "device_name": "/dev/sda1", "bytes_per_sector": 512},
                    {"partition_number": 2, "offset": "2097152", "length": "2147483648", "attribute": 1, "mount_path": "/boot", "file_system": "ext4", "device_name": "/dev/sda2"},
                    {"partition_number": 3, "offset": "2149580800", "length": "40797028352", "attribute": 0, "file_system": "LVM2_member", "device_name": "/dev/sda3", "alias_name": "/dev/sda3"},
                ]},
                "mount_map": {
                    "/": {"device_name": "/dev/ubuntu-vg/ubuntu-lv", "disk_number": -1, "image_path": "ubuntu-vg=ubuntu-lv.img", "mount_path": "/", "partition_number": -1},
                    "/boot": {"device_name": "/dev/sda2", "disk_number": 0, "image_path": "sda.img", "mount_path": "/boot", "partition_number": 2},
                },
                "volume_groups": [{
                    "extent_size": 4194304,
                    "logical_volumes": [{"file_system": "ext4", "name": "ubuntu-lv", "size": 20963131392u64, "uuid": "Lvlvlv-1111-2222-3333-4444-5555-lvlvlv"}],
                    "mda_size": 1044480,
                    "name": "ubuntu-vg",
                    "physical_volumes": [{"name": "/dev/sda3", "size": 40795979776u64, "uuid": "Pvpvpv-1111-2222-3333-4444-5555-pvpvpv"}],
                    "total_size": 40795979776u64,
                    "uuid": "Vgvgvg-1111-2222-3333-4444-5555-vgvgvg",
                }],
            },
            "disk_images": [
                {"image_name": "sda.img", "disk_number": "0", "disk_layout": "GPT"},
                {"image_name": "ubuntu-vg=ubuntu-lv.img", "disk_number": "-1", "disk_layout": "GPT"},
            ],
        })
    }

    pub(crate) fn lvm_objects() -> Vec<(String, u64, u64)> {
        vec![("v/sda.img".into(), 1, 42949672960), ("v/ubuntu-vg=ubuntu-lv.img".into(), 2, 20963131392)]
    }

    #[test]
    fn logical_volumes_are_not_disks() {
        let (doc, objects) = (lvm_doc(), lvm_objects());
        let vgs = volume_groups(&doc, &objects).unwrap();
        let disks = disks(&doc, &objects, &vgs).unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].name(), "sda");
        assert_eq!(disks[0].partitions[2].fs, "LVM2_member");
        let [vg] = vgs.as_slice() else { panic!() };
        assert_eq!((vg.name.as_str(), vg.pv_device.as_str(), vg.pv_size), ("ubuntu-vg", "/dev/sda3", 40795979776));
        let lv = &vg.lvs[0];
        assert_eq!((lv.name.as_str(), lv.mount_path.as_str(), lv.size), ("ubuntu-lv", "/", 20963131392));
        assert_eq!(lv.image, Some(("v/ubuntu-vg=ubuntu-lv.img".into(), 2)));
        assert!(vg.is_system());
        // A version without the LV's image: the volume group is known, its LV has no image.
        let vgs = volume_groups(&doc, &objects[..1]).unwrap();
        assert_eq!(vgs[0].lvs[0].image, None);
        // Sizes not in whole extents: not described well enough.
        let mut bad = lvm_doc();
        bad["device_spec"]["volume_groups"][0]["logical_volumes"][0]["size"] = serde_json::json!(1000);
        assert!(volume_groups(&bad, &objects).is_none());
    }

    #[test]
    fn empty_partitions_left_out() {
        let doc = serde_json::json!({
            "device_spec": {
                "images": [{"image_name": "sda.img", "length": 1 << 30}],
                "disk_layout": {"0": [
                    {"partition_number": 1, "offset": 1048576, "length": 0, "bytes_per_sector": 512},
                    {"partition_number": 2, "offset": 2097152, "length": 1048576, "mount_path": "/"},
                    {"partition_number": 3, "offset": u64::MAX, "length": 1048576},
                ]},
            },
        });
        let disks = disks(&doc, &[("v/sda.img".into(), 1, 1 << 30)], &[]).unwrap();
        assert_eq!(disks[0].partitions.iter().map(|p| p.number).collect::<Vec<_>>(), vec![2]);
    }
}
