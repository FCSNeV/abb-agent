//! The volume group described by the metadata text: physical volumes, logical volumes and the
//! segments that map logical extents onto physical ones.

use crate::text::{Node, Value};
use crate::{Error, Result, SECTOR};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalVolume {
    /// Name inside the metadata (`pv0`), which segments refer to.
    pub key: String,
    pub id: String,
    /// Device the PV was on when the metadata was written ("hint only" for LVM).
    pub device_hint: Option<String>,
    /// Bytes, as recorded in the metadata (0 if not recorded).
    pub dev_size: u64,
    /// Bytes from the start of the PV to its first extent.
    pub pe_start: u64,
    pub pe_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    /// `striped` with one stripe: `extent_count` extents from extent `pe` of PV `pv` (its key).
    Linear { pv: String, pe: u64 },
    /// Anything else: more stripes, mirror, raid, thin, cache, snapshot, … (type name).
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub start_extent: u64,
    pub extent_count: u64,
    pub kind: SegmentKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalVolume {
    pub name: String,
    pub id: String,
    pub status: Vec<String>,
    /// Sorted by `start_extent`.
    pub segments: Vec<Segment>,
}

/// A run of an LV that lies contiguously on the PV, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub lv_offset: u64,
    /// From the start of the PV (its first sector, where the label area is).
    pub pv_offset: u64,
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeGroup {
    pub name: String,
    pub id: String,
    pub seqno: u64,
    pub status: Vec<String>,
    /// Bytes.
    pub extent_size: u64,
    pub pvs: Vec<PhysicalVolume>,
    pub lvs: Vec<LogicalVolume>,
}

fn format_err(what: String) -> Error {
    Error::Format(what)
}

fn uint(n: &Node, key: &str, ctx: &str) -> Result<u64> {
    let v = n.int(key).ok_or_else(|| format_err(format!("{ctx}: no {key}")))?;
    u64::try_from(v).map_err(|_| format_err(format!("{ctx}: negative {key}")))
}

fn string(n: &Node, key: &str, ctx: &str) -> Result<String> {
    n.str(key).map(str::to_string).ok_or_else(|| format_err(format!("{ctx}: no {key}")))
}

fn sectors(n: &Node, key: &str, ctx: &str) -> Result<u64> {
    uint(n, key, ctx)?.checked_mul(SECTOR).ok_or_else(|| format_err(format!("{ctx}: {key} out of range")))
}

impl LogicalVolume {
    pub fn extent_count(&self) -> u64 {
        self.segments.iter().map(|s| s.extent_count).sum()
    }

    /// Visible to the user (not an internal LV of a thin pool, raid, mirror or snapshot).
    pub fn visible(&self) -> bool {
        self.status.iter().any(|s| s == "VISIBLE")
    }
}

impl VolumeGroup {
    /// The volume group of parsed metadata text: the one section at the top (LVM writes the
    /// VG section and a few settings such as `contents` and `version` next to it).
    pub fn from_metadata(root: &Node) -> Result<VolumeGroup> {
        let sections: Vec<&(String, Node)> = root.entries().iter().filter(|(_, n)| matches!(n, Node::Section(_))).collect();
        let [(name, vg)] = sections.as_slice() else {
            return Err(format_err(format!("{} volume group sections in the metadata", sections.len())));
        };
        if let Some(c) = root.str("contents")
            && c != "Text Format Volume Group"
        {
            return Err(format_err(format!("contents {c:?}")));
        }
        let ctx = format!("VG {name}");
        if let Some(f) = vg.str("format")
            && f != "lvm2"
        {
            return Err(Error::Unsupported(format!("{ctx}: format {f:?}")));
        }
        let extent_size = sectors(vg, "extent_size", &ctx)?;
        if extent_size == 0 {
            return Err(format_err(format!("{ctx}: extent_size 0")));
        }
        let mut pvs = Vec::new();
        for (key, p) in vg.section("physical_volumes").map(Node::entries).unwrap_or_default() {
            let ctx = format!("{ctx}, PV {key}");
            pvs.push(PhysicalVolume {
                key: key.clone(),
                id: string(p, "id", &ctx)?,
                device_hint: p.str("device").map(str::to_string),
                dev_size: if p.get("dev_size").is_some() { sectors(p, "dev_size", &ctx)? } else { 0 },
                pe_start: sectors(p, "pe_start", &ctx)?,
                pe_count: uint(p, "pe_count", &ctx)?,
            });
        }
        let mut lvs = Vec::new();
        for (lv_name, l) in vg.section("logical_volumes").map(Node::entries).unwrap_or_default() {
            let ctx = format!("{ctx}, LV {lv_name}");
            let mut segments = Vec::new();
            for (key, s) in l.entries().iter().filter(|(k, n)| k.starts_with("segment") && matches!(n, Node::Section(_))) {
                let ctx = format!("{ctx}, {key}");
                let kind = match string(s, "type", &ctx)?.as_str() {
                    "striped" if s.int("stripe_count") == Some(1) => match s.array("stripes").unwrap_or_default() {
                        [Value::Str(pv), Value::Int(pe)] => SegmentKind::Linear {
                            pv: pv.clone(),
                            pe: u64::try_from(*pe).map_err(|_| format_err(format!("{ctx}: negative extent")))?,
                        },
                        _ => return Err(format_err(format!("{ctx}: bad stripes"))),
                    },
                    "striped" => SegmentKind::Other(format!("striped ({} stripes)", s.int("stripe_count").unwrap_or(0))),
                    other => SegmentKind::Other(other.to_string()),
                };
                segments.push(Segment { start_extent: uint(s, "start_extent", &ctx)?, extent_count: uint(s, "extent_count", &ctx)?, kind });
            }
            if let Some(n) = l.int("segment_count")
                && usize::try_from(n).ok() != Some(segments.len())
            {
                return Err(format_err(format!("{ctx}: segment_count {n}, {} segments", segments.len())));
            }
            segments.sort_by_key(|s| s.start_extent);
            lvs.push(LogicalVolume {
                name: lv_name.clone(),
                id: string(l, "id", &ctx)?,
                status: l.strings("status").into_iter().map(str::to_string).collect(),
                segments,
            });
        }
        Ok(VolumeGroup {
            name: name.clone(),
            id: string(vg, "id", &ctx)?,
            seqno: uint(vg, "seqno", &ctx)?,
            status: vg.strings("status").into_iter().map(str::to_string).collect(),
            extent_size,
            pvs,
            lvs,
        })
    }

    pub fn lv(&self, name: &str) -> Option<&LogicalVolume> {
        self.lvs.iter().find(|l| l.name == name)
    }

    pub fn lv_by_id(&self, id: &str) -> Option<&LogicalVolume> {
        self.lvs.iter().find(|l| l.id == id)
    }

    pub fn lv_size(&self, lv: &LogicalVolume) -> u64 {
        lv.extent_count() * self.extent_size
    }

    /// Where `lv` lies on its PV: one run per segment, in LV order. Only linear LVs whose
    /// segments cover the LV from extent 0 without gaps, inside the PV's extents.
    pub fn extents(&self, lv: &LogicalVolume) -> Result<Vec<Extent>> {
        let ctx = format!("VG {}, LV {}", self.name, lv.name);
        let mut out = Vec::with_capacity(lv.segments.len());
        let mut next = 0;
        for s in &lv.segments {
            let (pv, pe) = match &s.kind {
                SegmentKind::Linear { pv, pe } => (pv, pe),
                SegmentKind::Other(t) => return Err(Error::Unsupported(format!("{ctx}: {t} segment"))),
            };
            if s.start_extent != next {
                return Err(format_err(format!("{ctx}: segments do not follow each other at extent {next}")));
            }
            let p = self.pvs.iter().find(|p| p.key == *pv).ok_or_else(|| format_err(format!("{ctx}: unknown PV {pv}")))?;
            if pe.checked_add(s.extent_count).is_none_or(|e| e > p.pe_count) || s.extent_count == 0 {
                return Err(format_err(format!("{ctx}: extents {pe}+{} outside PV {pv}", s.extent_count)));
            }
            out.push(Extent {
                lv_offset: s.start_extent * self.extent_size,
                pv_offset: p.pe_start + pe * self.extent_size,
                len: s.extent_count * self.extent_size,
            });
            next = s.start_extent + s.extent_count;
        }
        Ok(out)
    }

    /// Whether this crate describes the whole volume group exactly: one PV, and every LV a
    /// visible linear one on it, with no two LVs sharing an extent. Internal LVs (thin pools,
    /// raid and mirror legs, snapshot stores) are hidden and refused here.
    pub fn check_supported(&self) -> Result<()> {
        let ctx = format!("VG {}", self.name);
        if self.pvs.len() != 1 {
            return Err(Error::Unsupported(format!("{ctx}: {} physical volumes (one is supported)", self.pvs.len())));
        }
        if self.status.iter().any(|s| s == "PARTIAL" || s == "EXPORTED") {
            return Err(Error::Unsupported(format!("{ctx}: status {:?}", self.status)));
        }
        let mut used: Vec<(u64, u64, &str)> = Vec::new();
        for lv in &self.lvs {
            if !lv.visible() {
                return Err(Error::Unsupported(format!("{ctx}: internal LV {} (thin pool, raid, mirror or snapshot)", lv.name)));
            }
            for e in self.extents(lv)? {
                used.push((e.pv_offset, e.pv_offset + e.len, &lv.name));
            }
        }
        used.sort_unstable();
        if let Some(w) = used.windows(2).find(|w| w[1].0 < w[0].1) {
            return Err(format_err(format!("{ctx}: LVs {} and {} share extents", w[0].2, w[1].2)));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::text::parse;

    /// Metadata as LVM writes it for a default install plus a second LV in two segments.
    pub(crate) const META: &str = r#"vg0 {
id = "Aaaaaa-1111-2222-3333-4444-5555-bbbbbb"
seqno = 7
format = "lvm2"			# informational
status = ["RESIZEABLE", "READ", "WRITE"]
flags = []
extent_size = 8192		# 4 Megabytes
max_lv = 0
max_pv = 0
metadata_copies = 0

physical_volumes {

pv0 {
id = "Cccccc-1111-2222-3333-4444-5555-dddddd"
device = "/dev/vda3"	# Hint only

status = ["ALLOCATABLE"]
flags = []
dev_size = 81780736	# 38.9961 Gigabytes
pe_start = 2048
pe_count = 9982	# 38.9922 Gigabytes
}
}

logical_volumes {

root {
id = "Eeeeee-1111-2222-3333-4444-5555-ffffff"
status = ["READ", "WRITE", "VISIBLE"]
flags = []
creation_time = 1700000000	# 2023-11-14 22:13:20 +0000
creation_host = "test"
segment_count = 1

segment1 {
start_extent = 0
extent_count = 4991	# 19.4961 Gigabytes

type = "striped"
stripe_count = 1	# linear

stripes = [
"pv0", 0
]
}
}

data {
id = "Gggggg-1111-2222-3333-4444-5555-hhhhhh"
status = ["READ", "WRITE", "VISIBLE"]
flags = []
segment_count = 2

segment2 {
start_extent = 100
extent_count = 50

type = "striped"
stripe_count = 1	# linear

stripes = [
"pv0", 5200
]
}
segment1 {
start_extent = 0
extent_count = 100

type = "striped"
stripe_count = 1	# linear

stripes = [
"pv0", 5000
]
}
}
}

}
# Generated by LVM2 version 2.03.16(2) (2022-05-18): Thu Nov 14 22:13:20 2023

contents = "Text Format Volume Group"
version = 1

description = "Write from lvcreate -n data -l 100 vg0."

creation_host = "test"	# Linux test 6.8.0 #1 SMP x86_64
creation_time = 1700000000	# Thu Nov 14 22:13:20 2023
"#;

    pub(crate) fn vg(text: &str) -> Result<VolumeGroup> {
        VolumeGroup::from_metadata(&parse(text.as_bytes())?)
    }

    #[test]
    fn default_layout() {
        let vg = vg(META).unwrap();
        assert_eq!((vg.name.as_str(), vg.seqno, vg.extent_size), ("vg0", 7, 4 << 20));
        assert_eq!(vg.id, "Aaaaaa-1111-2222-3333-4444-5555-bbbbbb");
        let pv = &vg.pvs[0];
        assert_eq!((pv.key.as_str(), pv.pe_start, pv.pe_count, pv.dev_size), ("pv0", 1 << 20, 9982, 81780736 * 512));
        assert_eq!(pv.device_hint.as_deref(), Some("/dev/vda3"));
        let root = vg.lv("root").unwrap();
        assert_eq!(vg.lv_size(root), 4991 * (4 << 20));
        assert_eq!(vg.extents(root).unwrap(), [Extent { lv_offset: 0, pv_offset: 1 << 20, len: 4991 * (4 << 20) }]);
        // Segments are put in LV order whatever their order in the text.
        let data = vg.lv_by_id("Gggggg-1111-2222-3333-4444-5555-hhhhhh").unwrap();
        assert_eq!(
            vg.extents(data).unwrap(),
            [
                Extent { lv_offset: 0, pv_offset: (1 << 20) + 5000 * (4 << 20), len: 100 * (4 << 20) },
                Extent { lv_offset: 100 * (4 << 20), pv_offset: (1 << 20) + 5200 * (4 << 20), len: 50 * (4 << 20) },
            ]
        );
        vg.check_supported().unwrap();
    }

    fn unsupported(text: &str) -> String {
        match vg(text).and_then(|v| v.check_supported()) {
            Err(Error::Unsupported(s)) => s,
            r => panic!("expected unsupported, got {r:?}"),
        }
    }

    fn malformed(text: &str) -> String {
        match vg(text).and_then(|v| v.check_supported()) {
            Err(Error::Format(s)) => s,
            r => panic!("expected a format error, got {r:?}"),
        }
    }

    #[test]
    fn refused_layouts() {
        let striped = META.replacen("stripe_count = 1\t# linear\n\nstripes = [\n\"pv0\", 0\n]", "stripe_count = 2\n\nstripes = [\n\"pv0\", 0,\n\"pv0\", 9000\n]", 1);
        assert!(unsupported(&striped).contains("striped (2 stripes)"));
        let thin = META.replacen("type = \"striped\"\nstripe_count = 1\t# linear\n\nstripes = [\n\"pv0\", 0\n]", "type = \"thin\"\nthin_pool = \"pool\"", 1);
        assert!(unsupported(&thin).contains("thin segment"));
        let hidden = META.replacen("status = [\"READ\", \"WRITE\", \"VISIBLE\"]", "status = [\"READ\", \"WRITE\"]", 1);
        assert!(unsupported(&hidden).contains("internal LV root"));
        let two_pvs = META.replacen(
            "}\n}\n\nlogical_volumes",
            "}\n\npv1 {\nid = \"x\"\npe_start = 2048\npe_count = 10\n}\n}\n\nlogical_volumes",
            1,
        );
        assert!(unsupported(&two_pvs).contains("2 physical volumes"));
        assert!(unsupported(&META.replacen("format = \"lvm2\"", "format = \"lvm1\"", 1)).contains("lvm1"));
        assert!(unsupported(&META.replacen("\"RESIZEABLE\", ", "\"PARTIAL\", ", 1)).contains("PARTIAL"));
    }

    #[test]
    fn malformed_layouts() {
        // Extents past the end of the PV.
        assert!(malformed(&META.replacen("pe_count = 9982", "pe_count = 4000", 1)).contains("outside PV"));
        // Two LVs on the same extents.
        assert!(malformed(&META.replacen("\"pv0\", 5000", "\"pv0\", 4900", 1)).contains("share extents"));
        // A gap between the segments of an LV.
        assert!(malformed(&META.replacen("start_extent = 100", "start_extent = 101", 1)).contains("do not follow"));
        // A segment on a PV that is not there.
        assert!(malformed(&META.replacen("\"pv0\", 5200", "\"pv9\", 5200", 1)).contains("unknown PV"));
        assert!(malformed(&META.replacen("segment_count = 2", "segment_count = 3", 1)).contains("segment_count"));
        assert!(malformed(&META.replacen("extent_size = 8192", "extent_size = 0", 1)).contains("extent_size 0"));
        assert!(malformed(&META.replacen("seqno = 7", "seqno = -7", 1)).contains("negative seqno"));
        assert!(malformed(&format!("{META}\nother {{\n}}\n")).contains("2 volume group sections"));
    }
}
