//! Changing B-trees. See docs/apfs-write-spec.md section 4.
//!
//! A node is never edited in place: it is read into a list of records, the list
//! is changed, and a fresh compact node is written. That is what a newly created
//! node looks like, so it is valid by construction.

use std::cmp::Ordering;
use std::sync::Arc;

use arca_core::btree::Node;
use arca_core::Result;

use crate::txn::{corrupt, Txn};
use crate::{put_u16, put_u32, put_u64, u16_at, u32_at, u64_at};

const NODE_HEADER: usize = 56;
const FOOTER_LEN: usize = 40;
const BTNODE_ROOT: u16 = 1;
const BTNODE_LEAF: u16 = 2;
const BTNODE_FIXED: u16 = 4;
const TYPE_ROOT: u32 = 2;
const TYPE_NODE: u32 = 3;
const NONE: u16 = 0xFFFF;

/// Which tree: it decides where nodes live and how keys compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    ContainerOmap,
    VolumeOmap,
    Fs,
    ExtentRef,
}

impl Kind {
    fn is_omap(self) -> bool {
        matches!(self, Kind::ContainerOmap | Kind::VolumeOmap)
    }
}

pub(crate) type Record = (Vec<u8>, Vec<u8>);

pub(crate) enum Edit<'e> {
    Insert(&'e [u8], &'e [u8]),
    /// Replaces the record with key `old`. The new key must sort in the same place.
    Replace { old: &'e [u8], key: &'e [u8], value: &'e [u8] },
    Remove(&'e [u8]),
}

impl Edit<'_> {
    fn target(&self) -> &[u8] {
        match self {
            Edit::Insert(key, _) | Edit::Remove(key) => key,
            Edit::Replace { old, .. } => old,
        }
    }
}

/// Changes to a tree's footer gathered during one edit.
#[derive(Default)]
struct Stats {
    keys: i64,
    nodes: i64,
    longest_key: usize,
    longest_value: usize,
}

struct Parsed {
    head: Vec<u8>,
    flags: u16,
    level: u16,
    records: Vec<Record>,
    footer: Option<Vec<u8>>,
}

fn id_and_type(key: &[u8]) -> (u64, u8) {
    let raw = if key.len() >= 8 { u64_at(key, 0) } else { 0 };
    (raw & 0x0FFF_FFFF_FFFF_FFFF, (raw >> 60) as u8)
}

/// Orders two keys of a tree. A key cut short after its fixed part sorts before
/// every complete key of the same object and type.
pub(crate) fn compare(kind: Kind, a: &[u8], b: &[u8]) -> Ordering {
    if kind.is_omap() {
        return (u64_at(a, 0), u64_at(a, 8)).cmp(&(u64_at(b, 0), u64_at(b, 8)));
    }
    let first = id_and_type(a).cmp(&id_and_type(b));
    if first != Ordering::Equal || kind == Kind::ExtentRef {
        return first;
    }
    let number = |k: &[u8]| (k.len() >= 16).then(|| u64_at(k, 8));
    match id_and_type(a).1 {
        // File extents by offset, sibling links by sibling id.
        8 | 5 => number(a).cmp(&number(b)),
        // Directory entries by name hash, then by the bytes of the name.
        9 => {
            let part = |k: &[u8]| (k.len() >= 12).then(|| (u32_at(k, 8) >> 10, k[12..].to_vec()));
            part(a).cmp(&part(b))
        }
        // Extended attributes by name.
        4 => {
            let name = |k: &[u8]| (k.len() >= 10).then(|| k[10..].to_vec());
            name(a).cmp(&name(b))
        }
        _ => Ordering::Equal,
    }
}

fn parse(kind: Kind, data: &[u8]) -> Result<Parsed> {
    let node = Node::parse(Arc::new(data.to_vec()))?;
    let flags = u16_at(data, 32);
    if (flags & BTNODE_FIXED != 0) != kind.is_omap() {
        return Err(corrupt("B-tree node of the wrong form for its tree"));
    }
    let mut records = Vec::with_capacity(node.nkeys());
    for i in 0..node.nkeys() {
        let (key, value) = node.entry(i, 16, 16)?;
        if !node.is_leaf() && value.len() != 8 {
            return Err(corrupt("child pointer of the wrong size"));
        }
        records.push((key.to_vec(), value.to_vec()));
    }
    if records.windows(2).any(|w| compare(kind, &w[0].0, &w[1].0) != Ordering::Less) {
        return Err(corrupt("B-tree keys are out of order"));
    }
    let footer = node.is_root().then(|| data[data.len() - FOOTER_LEN..].to_vec());
    Ok(Parsed { head: data[..32].to_vec(), flags, level: u16_at(data, 34), records, footer })
}

/// A fresh node holding `n.records`, or `None` when they do not fit.
fn serialise(kind: Kind, n: &Parsed, size: usize) -> Option<Vec<u8>> {
    let is_root = n.footer.is_some();
    let count = n.records.len();
    let fixed = kind.is_omap();
    let toc_len = if fixed {
        let value = if n.level == 0 { 16 } else { 8 };
        (size - NODE_HEADER) / (16 + value + 4) * 4
    } else {
        // Room for the entries, in steps of eight.
        8 * (count.div_ceil(8) * 8).max(8)
    };
    let key_bytes: usize = n.records.iter().map(|r| r.0.len()).sum();
    let value_bytes: usize = n.records.iter().map(|r| r.1.len()).sum();
    let values_end = size - if is_root { FOOTER_LEN } else { 0 };
    let keys = NODE_HEADER + toc_len;
    if count * if fixed { 4 } else { 8 } > toc_len || keys + key_bytes + value_bytes > values_end {
        return None;
    }
    let mut node = vec![0u8; size];
    node[..32].copy_from_slice(&n.head);
    let mut flags = n.flags & !(BTNODE_ROOT | BTNODE_LEAF);
    flags |= if is_root { BTNODE_ROOT } else { 0 } | if n.level == 0 { BTNODE_LEAF } else { 0 };
    put_u16(&mut node, 32, flags);
    put_u16(&mut node, 34, n.level);
    put_u32(&mut node, 36, count as u32);
    put_u16(&mut node, 42, toc_len as u16);
    let (mut key_at, mut value_at) = (0usize, 0usize);
    for (i, (key, value)) in n.records.iter().enumerate() {
        node[keys + key_at..keys + key_at + key.len()].copy_from_slice(key);
        value_at += value.len();
        node[values_end - value_at..values_end - value_at + value.len()].copy_from_slice(value);
        if fixed {
            put_u16(&mut node, NODE_HEADER + i * 4, key_at as u16);
            put_u16(&mut node, NODE_HEADER + i * 4 + 2, value_at as u16);
        } else {
            let at = NODE_HEADER + i * 8;
            put_u16(&mut node, at, key_at as u16);
            put_u16(&mut node, at + 2, key.len() as u16);
            put_u16(&mut node, at + 4, value_at as u16);
            put_u16(&mut node, at + 6, value.len() as u16);
        }
        key_at += key.len();
    }
    put_u16(&mut node, 44, key_bytes as u16);
    put_u16(&mut node, 46, (values_end - value_bytes - keys - key_bytes) as u16);
    put_u16(&mut node, 48, NONE);
    put_u16(&mut node, 52, NONE);
    if let Some(footer) = &n.footer {
        node[size - FOOTER_LEN..].copy_from_slice(footer);
    }
    Some(node)
}

impl Txn<'_> {
    /// Where node `id` of a tree is: its block, and for a virtual node the
    /// transaction its object-map record carries.
    fn locate(&mut self, kind: Kind, id: u64) -> Result<(u64, u64)> {
        if kind != Kind::Fs {
            return Ok((id, 0));
        }
        let (key, value) = self.omap_record(id)?;
        Ok((u64_at(&value, 8), u64_at(&key, 8)))
    }

    /// The object-map record of virtual object `oid`, as this transaction sees it.
    pub(crate) fn omap_record(&mut self, oid: u64) -> Result<Record> {
        let root = self.vol.as_ref().expect("volume loaded").omap_root;
        let mut target = vec![0u8; 16];
        put_u64(&mut target, 0, oid);
        put_u64(&mut target, 8, self.xid);
        match self.find_le(Kind::VolumeOmap, root, &target)? {
            Some((key, value)) if u64_at(&key, 0) == oid && u32_at(&value, 0) == 0 && u32_at(&value, 4) as usize == self.block_size => {
                Ok((key, value))
            }
            _ => Err(corrupt(format!("object {oid:#x} is not in the volume's object map"))),
        }
    }

    fn load(&mut self, kind: Kind, id: u64) -> Result<(Parsed, u64, u64)> {
        let (block, record_xid) = self.locate(kind, id)?;
        let data = match self.blocks.get(&block) {
            Some(data) => data.clone(),
            None => self.c.read_object(block)?.to_vec(),
        };
        if u64_at(&data, 8) != id {
            return Err(corrupt(format!("B-tree node {id:#x} has the wrong id")));
        }
        Ok((parse(kind, &data)?, block, record_xid))
    }

    /// The record with the greatest key that is not after `target`.
    pub(crate) fn find_le(&mut self, kind: Kind, root: u64, target: &[u8]) -> Result<Option<Record>> {
        let mut id = root;
        for _ in 0..16 {
            let (node, _, _) = self.load(kind, id)?;
            let Some(i) = node.records.iter().rposition(|r| compare(kind, &r.0, target) != Ordering::Greater) else {
                return Ok(None);
            };
            if node.level == 0 {
                return Ok(Some(node.records[i].clone()));
            }
            id = u64_at(&node.records[i].1, 0);
        }
        Err(corrupt("B-tree is too deep"))
    }

    /// The record with exactly this key.
    pub(crate) fn get(&mut self, kind: Kind, root: u64, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.find_le(kind, root, key)?.filter(|r| compare(kind, &r.0, key) == Ordering::Equal).map(|r| r.1))
    }

    /// Every record from `start` on, in order, for as long as `keep` accepts the key.
    pub(crate) fn scan(&mut self, kind: Kind, root: u64, start: &[u8], keep: &dyn Fn(&[u8]) -> bool) -> Result<Vec<Record>> {
        let mut found = Vec::new();
        self.walk(kind, root, start, keep, &mut found, &mut false, 0)?;
        Ok(found)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(&mut self, kind: Kind, id: u64, start: &[u8], keep: &dyn Fn(&[u8]) -> bool, found: &mut Vec<Record>, started: &mut bool, depth: u32) -> Result<bool> {
        if depth > 16 || found.len() > 4_000_000 {
            return Err(corrupt("B-tree is too deep or lists too many records"));
        }
        let (node, _, _) = self.load(kind, id)?;
        let first = match *started {
            true => 0,
            false => node.records.iter().rposition(|r| compare(kind, &r.0, start) != Ordering::Greater).unwrap_or(0),
        };
        for (key, value) in &node.records[first.min(node.records.len())..] {
            if node.level > 0 {
                if !self.walk(kind, u64_at(value, 0), start, keep, found, started, depth + 1)? {
                    return Ok(false);
                }
                *started = true;
            } else if *started || compare(kind, key, start) != Ordering::Less {
                *started = true;
                if !keep(key) {
                    return Ok(false);
                }
                found.push((key.clone(), value.clone()));
            }
        }
        Ok(true)
    }

    /// Applies one change to a tree and returns the id of its root afterwards.
    pub(crate) fn edit(&mut self, kind: Kind, root: u64, edit: Edit) -> Result<u64> {
        let mut stats = Stats::default();
        let result = self.edit_node(kind, root, true, &edit, &mut stats, 0)?;
        let new_root = result.first().map(|r| r.1).ok_or_else(|| corrupt("a B-tree lost its root"))?;
        // The footer of the root, which this edit has just rewritten.
        let (block, _) = self.locate(kind, new_root)?;
        let size = self.block_size;
        let data = self.blocks.get_mut(&block).ok_or_else(|| corrupt("B-tree root was not rewritten"))?;
        let footer = &mut data[size - FOOTER_LEN..];
        let keys = (u64_at(footer, 24) as i64 + stats.keys).max(0) as u64;
        let nodes = (u64_at(footer, 32) as i64 + stats.nodes).max(1) as u64;
        put_u64(footer, 24, keys);
        put_u64(footer, 32, nodes);
        let (longest_key, longest_value) = match kind {
            Kind::ExtentRef if keys == 0 => (0, 0),
            Kind::ExtentRef => (8, 20),
            _ => (u32_at(footer, 16).max(stats.longest_key as u32), u32_at(footer, 20).max(stats.longest_value as u32)),
        };
        put_u32(footer, 16, longest_key);
        put_u32(footer, 20, longest_value);
        Ok(new_root)
    }

    /// Changes the subtree under `id`. Returns what its parent must now hold for
    /// it: nothing if the node is gone, several entries if it was split.
    fn edit_node(&mut self, kind: Kind, id: u64, is_root: bool, edit: &Edit, stats: &mut Stats, depth: u32) -> Result<Vec<(Vec<u8>, u64)>> {
        if depth > 16 {
            return Err(corrupt("B-tree is too deep"));
        }
        let (mut node, block, record_xid) = self.load(kind, id)?;
        if node.footer.is_some() != is_root {
            return Err(corrupt("B-tree root flag in the wrong place"));
        }
        let target = edit.target();
        if node.level == 0 {
            let position = node.records.binary_search_by(|r| compare(kind, &r.0, target));
            match (edit, position) {
                (Edit::Insert(key, value), Err(i)) => {
                    node.records.insert(i, (key.to_vec(), value.to_vec()));
                    stats.keys += 1;
                    stats.longest_key = stats.longest_key.max(key.len());
                    stats.longest_value = stats.longest_value.max(value.len());
                }
                (Edit::Replace { key, value, .. }, Ok(i)) => {
                    node.records[i] = (key.to_vec(), value.to_vec());
                    let ordered = (i == 0 || compare(kind, &node.records[i - 1].0, key) == Ordering::Less)
                        && (i + 1 == node.records.len() || compare(kind, key, &node.records[i + 1].0) == Ordering::Less);
                    if !ordered {
                        return Err(corrupt("a replaced key would move"));
                    }
                    stats.longest_key = stats.longest_key.max(key.len());
                    stats.longest_value = stats.longest_value.max(value.len());
                }
                (Edit::Remove(_), Ok(i)) => {
                    node.records.remove(i);
                    stats.keys -= 1;
                }
                (Edit::Insert(..), Ok(_)) => return Err(corrupt("the record to insert already exists")),
                _ => return Err(corrupt("the record to change does not exist")),
            }
        } else {
            let i = node.records.iter().rposition(|r| compare(kind, &r.0, target) != Ordering::Greater).unwrap_or(0);
            let child = u64_at(&node.records[i].1, 0);
            let replacement = self.edit_node(kind, child, false, edit, stats, depth + 1)?;
            node.records.splice(i..=i, replacement.into_iter().map(|(key, id)| (key, id.to_le_bytes().to_vec())));
        }

        if node.records.is_empty() {
            if !is_root {
                self.drop_node(kind, id, block, record_xid)?;
                stats.nodes -= 1;
                return Ok(Vec::new());
            }
            node.level = 0;
        }
        let size = self.block_size;
        if let Some(data) = serialise(kind, &node, size) {
            let first = node.records.first().map(|r| r.0.clone()).unwrap_or_default();
            return Ok(vec![(first, self.put_node(kind, id, block, record_xid, data)?)]);
        }

        // Too full: split the records into nodes that fit.
        let mut pieces: Vec<Vec<Record>> = vec![std::mem::take(&mut node.records)];
        let mut i = 0;
        while i < pieces.len() {
            let trial = Parsed { head: node.head.clone(), flags: node.flags, level: node.level, records: pieces[i].clone(), footer: None };
            if serialise(kind, &trial, size).is_some() {
                i += 1;
                continue;
            }
            if pieces[i].len() < 2 {
                return Err(corrupt("a record is too large for a B-tree node"));
            }
            let total: usize = pieces[i].iter().map(|r| r.0.len() + r.1.len() + 8).sum();
            let mut bytes = 0;
            let mut cut = pieces[i].iter().position(|r| {
                bytes += r.0.len() + r.1.len() + 8;
                bytes * 2 >= total
            });
            cut = cut.map(|c| (c + 1).clamp(1, pieces[i].len() - 1));
            let upper = pieces[i].split_off(cut.unwrap_or(1));
            pieces.insert(i + 1, upper);
        }
        let mut entries = Vec::new();
        for (n, records) in pieces.into_iter().enumerate() {
            let first = records[0].0.clone();
            let part = Parsed { head: node.head.clone(), flags: node.flags, level: node.level, records, footer: None };
            let part_id = if n == 0 && !is_root {
                let data = serialise(kind, &part, size).expect("piece fits");
                self.put_node(kind, id, block, record_xid, data)?
            } else {
                stats.nodes += 1;
                self.new_node(kind, part)?
            };
            entries.push((first, part_id));
        }
        if !is_root {
            return Ok(entries);
        }
        // The root keeps its identity and becomes the parent of the pieces.
        let first = entries[0].0.clone();
        node.level += 1;
        node.records = entries.into_iter().map(|(key, id)| (key, id.to_le_bytes().to_vec())).collect();
        let data = serialise(kind, &node, size).ok_or_else(|| {
            let bytes: usize = node.records.iter().map(|r| r.0.len() + r.1.len()).sum();
            corrupt(format!("a B-tree root cannot hold its children ({kind:?}, level {}, {} children, {bytes} bytes)", node.level, node.records.len()))
        })?;
        Ok(vec![(first, self.put_node(kind, id, block, record_xid, data)?)])
    }

    /// Stores a node that existed before. Returns its id, which for a physical
    /// tree is its new block.
    fn put_node(&mut self, kind: Kind, id: u64, block: u64, record_xid: u64, mut data: Vec<u8>) -> Result<u64> {
        let xid = self.xid;
        put_u64(&mut data, 16, xid);
        if kind != Kind::Fs {
            let target = if self.fresh.contains(&block) { block } else { self.alloc_one()? };
            put_u64(&mut data, 8, target);
            if target != block {
                self.free(block, 1);
            }
            self.blocks.insert(target, data);
            self.objects.insert(target);
            return Ok(target);
        }
        let target = if record_xid == xid { block } else { self.alloc_one()? };
        self.blocks.insert(target, data);
        self.objects.insert(target);
        if target != block {
            let mut old = vec![0u8; 16];
            put_u64(&mut old, 0, id);
            put_u64(&mut old, 8, record_xid);
            let mut key = old.clone();
            put_u64(&mut key, 8, xid);
            let mut value = vec![0u8; 16];
            put_u32(&mut value, 4, self.block_size as u32);
            put_u64(&mut value, 8, target);
            self.volume_omap_edit(Edit::Replace { old: &old, key: &key, value: &value })?;
            self.free(block, 1);
        }
        Ok(id)
    }

    fn new_node(&mut self, kind: Kind, mut node: Parsed) -> Result<u64> {
        let block = self.alloc_one()?;
        let id = if kind == Kind::Fs {
            let oid = self.next_oid;
            self.next_oid += 1;
            let mut key = vec![0u8; 16];
            put_u64(&mut key, 0, oid);
            put_u64(&mut key, 8, self.xid);
            let mut value = vec![0u8; 16];
            put_u32(&mut value, 4, self.block_size as u32);
            put_u64(&mut value, 8, block);
            self.volume_omap_edit(Edit::Insert(&key, &value))?;
            oid
        } else {
            block
        };
        let storage = u32_at(&node.head, 24) & 0xC000_0000;
        debug_assert!(matches!(u32_at(&node.head, 24) & 0xFFFF, TYPE_ROOT | TYPE_NODE));
        put_u64(&mut node.head, 8, id);
        put_u64(&mut node.head, 16, self.xid);
        put_u32(&mut node.head, 24, storage | TYPE_NODE);
        let data = serialise(kind, &node, self.block_size).ok_or_else(|| corrupt("a new B-tree node does not fit"))?;
        self.blocks.insert(block, data);
        self.objects.insert(block);
        if kind != Kind::ContainerOmap {
            self.count_blocks(1);
        }
        Ok(id)
    }

    fn drop_node(&mut self, kind: Kind, id: u64, block: u64, record_xid: u64) -> Result<()> {
        if kind == Kind::Fs {
            let mut key = vec![0u8; 16];
            put_u64(&mut key, 0, id);
            put_u64(&mut key, 8, record_xid);
            self.volume_omap_edit(Edit::Remove(&key))?;
        }
        self.free(block, 1);
        if kind != Kind::ContainerOmap {
            self.count_blocks(-1);
        }
        Ok(())
    }
}
