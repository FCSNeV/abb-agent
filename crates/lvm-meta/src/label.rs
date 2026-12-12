//! The PV label (one of the first four sectors), the PV header after it, and the metadata areas
//! it points to: a 512-byte header, then the metadata text in a circular buffer.

use crate::text::parse;
use crate::vg::VolumeGroup;
use crate::{Error, INITIAL_CRC, Result, SECTOR, Source, crc, format_id, u32_at, u64_at};

const LABEL_ID: &[u8; 8] = b"LABELONE";
const LVM2_LABEL: &[u8; 8] = b"LVM2 001";
const LABEL_SCAN_SECTORS: u64 = 4;
const FMTT_MAGIC: &[u8; 16] = b" LVM2 x[5A%r0N*>";
const FMTT_VERSION: u32 = 1;
const MDA_HEADER_SIZE: u64 = 512;
const RAW_LOCN_IGNORED: u32 = 1;
/// Metadata text larger than this is refused (LVM's own default limit is far below).
const MAX_TEXT: u64 = 64 << 20;

/// A metadata area and the committed metadata text in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataArea {
    /// Bytes from the start of the PV.
    pub offset: u64,
    pub size: u64,
    /// Marked ignored (`pvchange --metadataignore`): LVM keeps no metadata there.
    pub ignored: bool,
    /// The committed text, without its trailing NUL; `None` if the area holds none.
    pub text: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalVolumeLabel {
    /// Sector holding the label (LVM writes it in sector 1).
    pub label_sector: u64,
    /// PV identifier, formatted as the tools print it.
    pub id: String,
    /// Bytes, as recorded in the header.
    pub device_size: u64,
    /// Data areas (offset, size in bytes; size 0: to the end of the device). The first offset is
    /// where the extents start (`pe_start`).
    pub data_areas: Vec<(u64, u64)>,
    pub metadata_areas: Vec<MetadataArea>,
}

impl PhysicalVolumeLabel {
    /// The volume group of the most recent metadata on this PV (highest `seqno`), `None` if the PV
    /// belongs to no volume group (no metadata, or every area ignored).
    pub fn volume_group(&self) -> Result<Option<VolumeGroup>> {
        let mut best: Option<VolumeGroup> = None;
        for a in &self.metadata_areas {
            let Some(text) = &a.text else { continue };
            let vg = VolumeGroup::from_metadata(&parse(text)?)?;
            if let Some(b) = &best
                && b.id != vg.id
            {
                return Err(Error::Format(format!("metadata areas of the PV name two VGs, {} and {}", b.name, vg.name)));
            }
            if best.as_ref().is_none_or(|b| vg.seqno > b.seqno) {
                best = Some(vg);
            }
        }
        if let Some(vg) = &best
            && !vg.pvs.iter().any(|p| p.id == self.id)
        {
            return Err(Error::Format(format!("VG {} does not list this PV ({})", vg.name, self.id)));
        }
        Ok(best)
    }
}

/// Reads the LVM label of the device or partition `src`: `Ok(None)` if it has none (not a PV).
pub fn read_pv(src: &(impl Source + ?Sized)) -> Result<Option<PhysicalVolumeLabel>> {
    let mut head = vec![0u8; (LABEL_SCAN_SECTORS * SECTOR) as usize];
    src.read_exact_at(&mut head, 0)?;
    for s in 0..LABEL_SCAN_SECTORS {
        let sec = &head[(s * SECTOR) as usize..((s + 1) * SECTOR) as usize];
        if &sec[0..8] != LABEL_ID {
            continue;
        }
        if u64_at(sec, 8) != s {
            return Err(Error::Format(format!("label in sector {s} says sector {}", u64_at(sec, 8))));
        }
        if crc(INITIAL_CRC, &sec[20..]) != u32_at(sec, 16) {
            return Err(Error::Format(format!("bad label checksum in sector {s}")));
        }
        if &sec[24..32] != LVM2_LABEL {
            return Err(Error::Unsupported(format!("label type {:?}", String::from_utf8_lossy(&sec[24..32]))));
        }
        return pv_header(src, s, sec).map(Some);
    }
    Ok(None)
}

fn pv_header(src: &(impl Source + ?Sized), sector: u64, sec: &[u8]) -> Result<PhysicalVolumeLabel> {
    let bad = |what: &str| Error::Format(format!("PV header: {what}"));
    let mut o = u32_at(sec, 20) as usize;
    if o < 32 || o + 40 > sec.len() {
        return Err(bad("offset out of the label sector"));
    }
    let raw_id = std::str::from_utf8(&sec[o..o + 32]).ok();
    let id = raw_id.and_then(format_id).ok_or_else(|| bad("PV identifier is not 32 characters"))?;
    let device_size = u64_at(sec, o + 32);
    o += 40;
    // Two lists of (offset, size), each ended by an offset of 0: data areas, metadata areas.
    let mut lists: [Vec<(u64, u64)>; 2] = [Vec::new(), Vec::new()];
    for list in &mut lists {
        loop {
            if o + 16 > sec.len() {
                return Err(bad("area lists run past the label sector"));
            }
            let (off, size) = (u64_at(sec, o), u64_at(sec, o + 8));
            o += 16;
            if off == 0 {
                break;
            }
            list.push((off, size));
        }
    }
    let [data_areas, mdas] = lists;
    let metadata_areas = mdas.into_iter().map(|(off, size)| metadata_area(src, off, size)).collect::<Result<_>>()?;
    Ok(PhysicalVolumeLabel { label_sector: sector, id, device_size, data_areas, metadata_areas })
}

fn metadata_area(src: &(impl Source + ?Sized), offset: u64, size: u64) -> Result<MetadataArea> {
    let bad = |what: String| Error::Format(format!("metadata area at {offset}: {what}"));
    if size <= MDA_HEADER_SIZE {
        return Err(bad(format!("size {size}")));
    }
    let mut h = vec![0u8; MDA_HEADER_SIZE as usize];
    src.read_exact_at(&mut h, offset)?;
    if crc(INITIAL_CRC, &h[4..]) != u32_at(&h, 0) {
        return Err(bad("bad header checksum".into()));
    }
    if &h[4..20] != FMTT_MAGIC {
        return Err(bad("bad magic".into()));
    }
    if u32_at(&h, 20) != FMTT_VERSION {
        return Err(bad(format!("version {}", u32_at(&h, 20))));
    }
    if u64_at(&h, 24) != offset || u64_at(&h, 32) != size {
        return Err(bad(format!("header says start {} size {}", u64_at(&h, 24), u64_at(&h, 32))));
    }
    // The first location is the committed metadata.
    let (r_off, r_size, r_crc, r_flags) = (u64_at(&h, 40), u64_at(&h, 48), u32_at(&h, 56), u32_at(&h, 60));
    let ignored = r_flags & RAW_LOCN_IGNORED != 0;
    if r_off == 0 || r_size == 0 || ignored {
        return Ok(MetadataArea { offset, size, ignored, text: None });
    }
    if r_off < MDA_HEADER_SIZE || r_off >= size || r_size > size - MDA_HEADER_SIZE || r_size > MAX_TEXT {
        return Err(bad(format!("metadata at {r_off} size {r_size} out of the area")));
    }
    // Text running past the end of the area continues after the header.
    let wrap = (r_off + r_size).saturating_sub(size);
    let mut text = vec![0u8; r_size as usize];
    let first = (r_size - wrap) as usize;
    src.read_exact_at(&mut text[..first], offset + r_off)?;
    src.read_exact_at(&mut text[first..], offset + MDA_HEADER_SIZE)?;
    if crc(crc(INITIAL_CRC, &text[..first]), &text[first..]) != r_crc {
        return Err(bad("bad metadata checksum".into()));
    }
    while text.last() == Some(&0) {
        text.pop();
    }
    Ok(MetadataArea { offset, size, ignored, text: Some(text) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vg::tests::META;

    /// The PV identifier in META.
    const PV_ID: &str = "Cccccc-1111-2222-3333-4444-5555-dddddd";
    const MDA_OFFSET: u64 = 4096;
    const MDA_SIZE: u64 = (1 << 20) - 4096;

    /// A PV as `pvcreate` + `vgcreate` lay it out: label in sector 1, one metadata area at 4 KiB
    /// up to the first extent at 1 MiB. The text is placed at `text_at` in the area.
    fn build(text: &[u8], text_at: u64) -> Vec<u8> {
        let mut d = vec![0u8; (1 << 20) + 4096];
        let id = PV_ID.replace('-', "");
        // Label sector.
        let l = 512;
        d[l..l + 8].copy_from_slice(LABEL_ID);
        d[l + 8..l + 16].copy_from_slice(&1u64.to_le_bytes());
        d[l + 20..l + 24].copy_from_slice(&32u32.to_le_bytes());
        d[l + 24..l + 32].copy_from_slice(LVM2_LABEL);
        let mut o = l + 32;
        d[o..o + 32].copy_from_slice(id.as_bytes());
        d[o + 32..o + 40].copy_from_slice(&(40u64 << 30).to_le_bytes());
        o += 40;
        for (off, size) in [(1u64 << 20, 0u64), (0, 0), (MDA_OFFSET, MDA_SIZE), (0, 0)] {
            d[o..o + 8].copy_from_slice(&off.to_le_bytes());
            d[o + 8..o + 16].copy_from_slice(&size.to_le_bytes());
            o += 16;
        }
        let c = crc(INITIAL_CRC, &d[l + 20..l + 512]);
        d[l + 16..l + 20].copy_from_slice(&c.to_le_bytes());
        // Metadata text with its NUL, wrapping after the header if it runs past the area.
        let mut t = text.to_vec();
        t.push(0);
        let m = MDA_OFFSET as usize;
        for (i, &b) in t.iter().enumerate() {
            let mut p = text_at + i as u64;
            if p >= MDA_SIZE {
                p = p - MDA_SIZE + MDA_HEADER_SIZE;
            }
            d[m + p as usize] = b;
        }
        let h = &mut d[m..m + 512];
        h[4..20].copy_from_slice(FMTT_MAGIC);
        h[20..24].copy_from_slice(&FMTT_VERSION.to_le_bytes());
        h[24..32].copy_from_slice(&MDA_OFFSET.to_le_bytes());
        h[32..40].copy_from_slice(&MDA_SIZE.to_le_bytes());
        h[40..48].copy_from_slice(&text_at.to_le_bytes());
        h[48..56].copy_from_slice(&(t.len() as u64).to_le_bytes());
        h[56..60].copy_from_slice(&crc(INITIAL_CRC, &t).to_le_bytes());
        let c = crc(INITIAL_CRC, &h[4..]);
        h[0..4].copy_from_slice(&c.to_le_bytes());
        d
    }

    fn meta() -> String {
        META.to_string()
    }

    #[test]
    fn reads_a_pv() {
        let d = build(meta().as_bytes(), 512);
        let pv = read_pv(&d).unwrap().unwrap();
        assert_eq!(pv.label_sector, 1);
        assert_eq!(pv.id, PV_ID);
        assert_eq!(pv.device_size, 40 << 30);
        assert_eq!(pv.data_areas, [(1 << 20, 0)]);
        assert_eq!(pv.metadata_areas.len(), 1);
        let a = &pv.metadata_areas[0];
        assert_eq!((a.offset, a.size, a.ignored), (MDA_OFFSET, MDA_SIZE, false));
        assert_eq!(a.text.as_deref(), Some(meta().as_bytes()));
        let vg = pv.volume_group().unwrap().unwrap();
        assert_eq!((vg.name.as_str(), vg.seqno), ("vg0", 7));
        vg.check_supported().unwrap();
    }

    #[test]
    fn metadata_wrapping_around_the_area() {
        let text = meta();
        // Starts 1000 bytes before the end of the area: the rest follows the header.
        let d = build(text.as_bytes(), MDA_SIZE - 1000);
        let pv = read_pv(&d).unwrap().unwrap();
        assert_eq!(pv.metadata_areas[0].text.as_deref(), Some(text.as_bytes()));
        assert_eq!(pv.volume_group().unwrap().unwrap().name, "vg0");
    }

    #[test]
    fn not_a_pv() {
        assert!(read_pv(&vec![0u8; 4096]).unwrap().is_none());
        // An ext4 superblock area, a GPT header: no label.
        let mut d = vec![0u8; 4096];
        d[512..520].copy_from_slice(b"EFI PART");
        assert!(read_pv(&d).unwrap().is_none());
    }

    fn format_error(d: &[u8]) -> String {
        match read_pv(d).and_then(|p| p.unwrap().volume_group()) {
            Err(Error::Format(s)) => s,
            r => panic!("expected a format error, got {r:?}"),
        }
    }

    #[test]
    fn damage_is_detected() {
        let good = build(meta().as_bytes(), 512);
        // A byte of the label sector.
        let mut d = good.clone();
        d[512 + 100] ^= 1;
        assert!(format_error(&d).contains("label checksum"));
        // A byte of the metadata area header.
        let mut d = good.clone();
        d[MDA_OFFSET as usize + 30] ^= 1;
        assert!(format_error(&d).contains("header checksum"));
        // A byte of the text.
        let mut d = good.clone();
        d[(MDA_OFFSET + 512 + 40) as usize] ^= 1;
        assert!(format_error(&d).contains("metadata checksum"));
        // A label claiming another sector.
        let mut d = good.clone();
        d[512 + 8] = 2;
        assert!(format_error(&d).contains("says sector 2"));
    }

    #[test]
    fn pv_not_in_its_vg() {
        let text = META.replace(PV_ID, "Zzzzzz-1111-2222-3333-4444-5555-zzzzzz");
        let d = build(text.as_bytes(), 512);
        assert!(format_error(&d).contains("does not list this PV"));
    }

    #[test]
    fn ignored_or_empty_area() {
        let mut d = build(meta().as_bytes(), 512);
        let m = MDA_OFFSET as usize;
        d[m + 60] = RAW_LOCN_IGNORED as u8;
        let c = crc(INITIAL_CRC, &d[m + 4..m + 512]);
        d[m..m + 4].copy_from_slice(&c.to_le_bytes());
        let pv = read_pv(&d).unwrap().unwrap();
        assert!(pv.metadata_areas[0].ignored && pv.metadata_areas[0].text.is_none());
        assert!(pv.volume_group().unwrap().is_none());
    }
}
