//! Embeds `assets/CraneIcon.ico` as the Windows PE icon resource (Explorer
//! file icon). The GNU toolchain has no windres here, so the ICO is converted
//! to a minimal COFF object with a `.rsrc` section and linked into the exe.

use std::env;
use std::fs;
use std::path::PathBuf;

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn w16(buf: &mut [u8], off: usize, value: u16) {
    buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

fn w32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

struct Icon {
    width: u8,
    height: u8,
    colors: u8,
    reserved: u8,
    planes: u16,
    bpp: u16,
    data: Vec<u8>,
}

struct Item {
    id: u16,
    data: Vec<u8>,
    id_dir: usize,
    lang_dir: usize,
    data_entry: usize,
    payload: usize,
}

struct Group {
    ty: u16,
    dir: usize,
    items: Vec<Item>,
}

fn write_dir(buf: &mut [u8], off: usize, count: u16) {
    w16(buf, off + 14, count);
}

fn write_entry(buf: &mut [u8], off: usize, name: u32, target: u32) {
    w32(buf, off, name);
    w32(buf, off + 4, target);
}

fn resource_object(ico: &[u8]) -> Vec<u8> {
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut icons = Vec::with_capacity(count);
    for i in 0..count {
        let e = &ico[6 + i * 16..6 + (i + 1) * 16];
        let size = u32::from_le_bytes(e[8..12].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(e[12..16].try_into().unwrap()) as usize;
        icons.push(Icon {
            width: e[0],
            height: e[1],
            colors: e[2],
            reserved: e[3],
            planes: u16::from_le_bytes([e[4], e[5]]),
            bpp: u16::from_le_bytes([e[6], e[7]]),
            data: ico[offset..offset + size].to_vec(),
        });
    }

    // RT_GROUP_ICON payload: header + one GRPICONDIRENTRY per image.
    let mut group = Vec::with_capacity(6 + icons.len() * 14);
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(icons.len() as u16).to_le_bytes());
    for (i, icon) in icons.iter().enumerate() {
        group.push(icon.width);
        group.push(icon.height);
        group.push(icon.colors);
        group.push(icon.reserved);
        group.extend_from_slice(&icon.planes.to_le_bytes());
        group.extend_from_slice(&icon.bpp.to_le_bytes());
        group.extend_from_slice(&(icon.data.len() as u32).to_le_bytes());
        group.extend_from_slice(&((i + 1) as u16).to_le_bytes());
    }

    let icon_resources: Vec<(u16, Vec<u8>)> = icons
        .into_iter()
        .enumerate()
        .map(|(i, icon)| ((i + 1) as u16, icon.data))
        .collect();
    let raw_groups = [(3u16, icon_resources), (14u16, vec![(1u16, group)])];

    // Layout: root dir, per-type dirs, per-id dirs, language dirs, data
    // entries, then aligned payloads.
    let mut cursor = 16 + 8 * raw_groups.len();
    let mut layout_groups: Vec<Group> = Vec::new();
    for (ty, items_data) in raw_groups {
        let dir = cursor;
        cursor += 16 + 8 * items_data.len();
        let mut items = Vec::new();
        for (id, data) in items_data {
            let id_dir = cursor;
            cursor += 24;
            let lang_dir = cursor;
            cursor += 24;
            let data_entry = cursor;
            cursor += 16;
            items.push(Item {
                id,
                data,
                id_dir,
                lang_dir,
                data_entry,
                payload: 0,
            });
        }
        layout_groups.push(Group { ty, dir, items });
    }
    let mut relocs = Vec::new();
    for group in &mut layout_groups {
        for item in &mut group.items {
            cursor = align4(cursor);
            item.payload = cursor;
            cursor += item.data.len();
            relocs.push(item.data_entry);
        }
    }

    let mut rsrc = vec![0u8; cursor];
    write_dir(&mut rsrc, 0, layout_groups.len() as u16);
    for (gi, group) in layout_groups.iter().enumerate() {
        write_entry(
            &mut rsrc,
            16 + gi * 8,
            u32::from(group.ty),
            0x8000_0000 | group.dir as u32,
        );
        write_dir(&mut rsrc, group.dir, group.items.len() as u16);
        for (ii, item) in group.items.iter().enumerate() {
            write_entry(
                &mut rsrc,
                group.dir + 16 + ii * 8,
                u32::from(item.id),
                0x8000_0000 | item.id_dir as u32,
            );
            write_dir(&mut rsrc, item.id_dir, 1);
            write_entry(
                &mut rsrc,
                item.id_dir + 16,
                0x0409,
                0x8000_0000 | item.lang_dir as u32,
            );
            write_dir(&mut rsrc, item.lang_dir, 1);
            write_entry(&mut rsrc, item.lang_dir + 16, 0x0409, item.data_entry as u32);
            rsrc[item.payload..item.payload + item.data.len()].copy_from_slice(&item.data);
            w32(&mut rsrc, item.data_entry, item.payload as u32);
            w32(&mut rsrc, item.data_entry + 4, item.data.len() as u32);
        }
    }

    // Minimal COFF object: one `.rsrc` section; each IMAGE_RESOURCE_DATA_ENTRY
    // OffsetToData gets an ADDR32NB relocation against the section symbol.
    let raw_off = 60usize;
    let reloc_off = align4(raw_off + rsrc.len());
    let reloc_len = relocs.len() * 10;
    let sym_off = align4(reloc_off + reloc_len);
    let mut out = vec![0u8; 60];
    w16(&mut out, 0, 0x8664); // IMAGE_FILE_MACHINE_AMD64
    w16(&mut out, 2, 1); // NumberOfSections
    w32(&mut out, 8, sym_off as u32); // PointerToSymbolTable
    w32(&mut out, 12, 1); // NumberOfSymbols
    out[20..28].copy_from_slice(b".rsrc\0\0\0");
    w32(&mut out, 28, rsrc.len() as u32); // VirtualSize
    w32(&mut out, 36, rsrc.len() as u32); // SizeOfRawData
    w32(&mut out, 40, raw_off as u32); // PointerToRawData
    w32(&mut out, 44, reloc_off as u32); // PointerToRelocations
    w16(&mut out, 52, relocs.len() as u16); // NumberOfRelocations
    w32(&mut out, 56, 0x4000_0040); // INITIALIZED_DATA | MEM_READ

    out.extend_from_slice(&rsrc);
    out.resize(reloc_off, 0);
    for &target in &relocs {
        let mut reloc = [0u8; 10];
        w32(&mut reloc, 0, target as u32);
        w16(&mut reloc, 8, 3); // IMAGE_REL_AMD64_ADDR32NB
        out.extend_from_slice(&reloc);
    }
    out.resize(sym_off + 18, 0); // section symbol, index 0
    out[sym_off..sym_off + 8].copy_from_slice(b".rsrc\0\0\0");
    w32(&mut out, sym_off + 8, 0); // Value
    w16(&mut out, sym_off + 12, 1); // SectionNumber
    w16(&mut out, sym_off + 14, 0); // Type
    out[sym_off + 16] = 3; // IMAGE_SYM_CLASS_STATIC
    out[sym_off + 17] = 0; // NumberOfAuxSymbols
    out.extend_from_slice(&0u32.to_le_bytes()); // empty string table
    out
}

fn main() {
    let icon_path = PathBuf::from("assets/CraneIcon.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico = fs::read(&icon_path).expect("read CraneIcon.ico");
    let obj = resource_object(&ico);
    let out_path = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("crane_icon.obj");
    fs::write(&out_path, obj).expect("write crane_icon.obj");
    println!("cargo:rustc-link-arg={}", out_path.display());
}
