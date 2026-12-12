//! LVM2 read from the raw device, without the LVM tools: the PV label and header, the metadata
//! area and the volume group described by the text metadata in it (layout as in lvm2's
//! `lib/label/label.h` and `lib/format_text/layout.h`).
//!
//! Only what a backup needs is read: which logical volumes there are, and where their extents
//! lie on the physical volume. [`VolumeGroup::check_supported`] tells whether a volume group is
//! one this crate can describe exactly (one PV, linear LVs); anything else is refused rather
//! than misread.

mod label;
mod text;
mod vg;

pub use label::{MetadataArea, PhysicalVolumeLabel, read_pv};
pub use text::{Node, Value, parse};
pub use vg::{Extent, LogicalVolume, PhysicalVolume, Segment, SegmentKind, VolumeGroup};

/// LVM's sector, the unit of `extent_size`, `pe_start` and `dev_size` in the metadata.
pub const SECTOR: u64 = 512;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// Not what LVM writes: bad magic, checksum or syntax, values out of range.
    Format(String),
    /// Valid LVM, but a layout this crate does not describe (thin, raid, several PVs…).
    Unsupported(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O: {e}"),
            Error::Format(s) => write!(f, "LVM format: {s}"),
            Error::Unsupported(s) => write!(f, "unsupported LVM: {s}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where the bytes are read from: a block device, an image file, a buffer in tests.
pub trait Source {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()>;
}

impl Source for [u8] {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        let s = usize::try_from(offset).ok().filter(|&s| s.checked_add(buf.len()).is_some_and(|e| e <= self.len()));
        match s {
            Some(s) => {
                buf.copy_from_slice(&self[s..s + buf.len()]);
                Ok(())
            }
            None => Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
        }
    }
}

impl Source for Vec<u8> {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.as_slice().read_exact_at(buf, offset)
    }
}

impl Source for std::fs::File {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, buf, offset)
    }
}

/// LVM's CRC (lvm2 `calc_crc`): CRC-32 with the reflected polynomial 0xEDB88320, no final
/// inversion; LVM starts it at [`INITIAL_CRC`].
pub fn crc(initial: u32, data: &[u8]) -> u32 {
    let mut c = initial;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
        }
    }
    c
}

pub const INITIAL_CRC: u32 = 0xf597_a6cf;

/// An LVM identifier as the tools print it (`6-4-4-4-4-4-6` characters), from the 32 characters
/// stored in the PV header or in a device-mapper UUID. `None` if it is not 32 characters.
pub fn format_id(raw: &str) -> Option<String> {
    if raw.len() != 32 || !raw.is_ascii() {
        return None;
    }
    let mut out = String::with_capacity(38);
    let mut pos = 0;
    for (i, n) in [6, 4, 4, 4, 4, 4, 6].into_iter().enumerate() {
        if i > 0 {
            out.push('-');
        }
        out.push_str(&raw[pos..pos + n]);
        pos += n;
    }
    Some(out)
}

/// VG and LV identifiers (formatted as [`format_id`]) of a device-mapper UUID set by LVM
/// (`LVM-<vg id><lv id>`, possibly followed by a suffix for internal devices such as `-cow`).
pub fn parse_dm_uuid(dm_uuid: &str) -> Option<(String, String, &str)> {
    let rest = dm_uuid.strip_prefix("LVM-")?;
    if rest.len() < 64 || !rest.is_char_boundary(64) {
        return None;
    }
    Some((format_id(&rest[..32])?, format_id(&rest[32..64])?, &rest[64..]))
}

pub(crate) fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

pub(crate) fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// lvm2's nibble-table implementation (`_calc_crc_old`), to check the bitwise one against.
    fn crc_lvm2(initial: u32, buf: &[u8]) -> u32 {
        const TAB: [u32; 16] = [
            0x00000000, 0x1db71064, 0x3b6e20c8, 0x26d930ac, 0x76dc4190, 0x6b6b51f4, 0x4db26158, 0x5005713c, 0xedb88320,
            0xf00f9344, 0xd6d6a3e8, 0xcb61b38c, 0x9b64c2b0, 0x86d3d2d4, 0xa00ae278, 0xbdbdf21c,
        ];
        let mut c = initial;
        for &b in buf {
            c ^= b as u32;
            c = (c >> 4) ^ TAB[(c & 0xf) as usize];
            c = (c >> 4) ^ TAB[(c & 0xf) as usize];
        }
        c
    }

    #[test]
    fn crc_matches_lvm2() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        for n in [0, 1, 2, 7, 508, 1000] {
            assert_eq!(crc(INITIAL_CRC, &data[..n]), crc_lvm2(INITIAL_CRC, &data[..n]));
        }
        // Chained over two pieces, as for metadata that wraps around the area.
        assert_eq!(crc(crc(INITIAL_CRC, &data[..300]), &data[300..]), crc(INITIAL_CRC, &data));
        // Standard CRC-32 of "123456789" is 0xCBF43926: same polynomial, with ~ before and after.
        assert_eq!(!crc(!0, b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn ids() {
        assert_eq!(format_id("abcdefGHIJklmnOPQRstuvWXYZ012345").unwrap(), "abcdef-GHIJ-klmn-OPQR-stuv-WXYZ-012345");
        assert!(format_id("short").is_none());
        let (vg, lv, suffix) =
            parse_dm_uuid("LVM-aaaaaaBBBBccccDDDDeeeeFFFFgggggg00000011112222333344445555666666-cow").unwrap();
        assert_eq!(vg, "aaaaaa-BBBB-cccc-DDDD-eeee-FFFF-gggggg");
        assert_eq!(lv, "000000-1111-2222-3333-4444-5555-666666");
        assert_eq!(suffix, "-cow");
        assert!(parse_dm_uuid("CRYPT-LUKS2-0123").is_none());
        assert!(parse_dm_uuid("LVM-tooshort").is_none());
    }
}

/// Reads the PV image named by `LVM_META_IMAGE` and prints what was found, to compare with the
/// LVM tools (`pvs`, `vgcfgbackup`): `LVM_META_IMAGE=pv.img cargo test -p lvm-meta -- --ignored`.
#[cfg(test)]
mod image {
    #[test]
    #[ignore]
    fn image_from_env() {
        let path = std::env::var("LVM_META_IMAGE").expect("LVM_META_IMAGE");
        let f = std::fs::File::open(path).unwrap();
        let pv = crate::read_pv(&f).unwrap().expect("no LVM label");
        println!("pv {} label_sector {} device_size {} data {:?}", pv.id, pv.label_sector, pv.device_size, pv.data_areas);
        for a in &pv.metadata_areas {
            println!("mda offset {} size {} ignored {} text {}", a.offset, a.size, a.ignored, a.text.as_ref().map_or(0, Vec::len));
        }
        let vg = pv.volume_group().unwrap().expect("no VG");
        println!("vg {} {} seqno {} extent_size {} supported {:?}", vg.name, vg.id, vg.seqno, vg.extent_size, vg.check_supported().map_err(|e| e.to_string()));
        for p in &vg.pvs {
            println!("  pv {} {} pe_start {} pe_count {} dev_size {}", p.key, p.id, p.pe_start, p.pe_count, p.dev_size);
        }
        for lv in &vg.lvs {
            println!("  lv {} {} size {} extents {:?}", lv.name, lv.id, vg.lv_size(lv), vg.extents(lv).map_err(|e| e.to_string()));
        }
        // The same VG as in a `vgcfgbackup` file of it, if one is named.
        if let Ok(backup) = std::env::var("LVM_META_VGBACKUP") {
            let text = std::fs::read(backup).unwrap();
            assert_eq!(crate::VolumeGroup::from_metadata(&crate::parse(&text).unwrap()).unwrap(), vg);
            println!("same as the vgcfgbackup file");
        }
    }
}
