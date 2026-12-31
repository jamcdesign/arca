//! APFS B-trees: node layout, search and in-order iteration.
//! See docs/apfs-read-spec.md section 5.

use std::cmp::Ordering;
use std::sync::Arc;

use crate::container::Container;
use crate::object::{ObjectHeader, OBJECT_TYPE_BTREE, OBJECT_TYPE_BTREE_NODE};
use crate::omap::Omap;
use crate::{u16_at, u32_at, u64_at, Error, Result};

const BTNODE_ROOT: u16 = 0x0001;
const BTNODE_LEAF: u16 = 0x0002;
const BTNODE_FIXED_KV_SIZE: u16 = 0x0004;
const BTNODE_HASHED: u16 = 0x0008;
const BTNODE_NOHEADER: u16 = 0x0010;

const NODE_DATA_START: usize = 0x38;
const BTREE_INFO_LEN: usize = 40;
const BTOFF_INVALID: u16 = 0xFFFF;
const MAX_DEPTH: u16 = 16;

fn corrupt(what: &str) -> Error {
    Error::Corrupt(format!("B-tree node: {what}"))
}

/// One validated B-tree node. Cheap to clone: the block is shared.
#[derive(Clone)]
pub struct Node {
    block: Arc<Vec<u8>>,
    flags: u16,
    level: u16,
    nkeys: usize,
    toc_start: usize,
    key_area_start: usize,
    val_area_end: usize,
}

impl Node {
    /// `block` must already have passed its checksum.
    pub fn parse(block: Arc<Vec<u8>>) -> Result<Node> {
        if block.len() < NODE_DATA_START + BTREE_INFO_LEN {
            return Err(corrupt("block too small"));
        }
        let object_type = ObjectHeader::parse(&block).object_type();
        let flags = u16_at(&block, 0x20);
        if flags & (BTNODE_HASHED | BTNODE_NOHEADER) != 0 {
            return Err(Error::Unsupported("hashed or header-less B-tree nodes".into()));
        }
        let is_root = flags & BTNODE_ROOT != 0;
        let expected_type = if is_root { OBJECT_TYPE_BTREE } else { OBJECT_TYPE_BTREE_NODE };
        if object_type != expected_type {
            return Err(corrupt("object type does not match the root flag"));
        }
        let level = u16_at(&block, 0x22);
        if level > MAX_DEPTH || (level == 0) != (flags & BTNODE_LEAF != 0) {
            return Err(corrupt("level does not match the leaf flag"));
        }
        let nkeys = u32_at(&block, 0x24) as usize;
        let toc_off = u16_at(&block, 0x28) as usize;
        let toc_len = u16_at(&block, 0x2A) as usize;
        let toc_start = NODE_DATA_START + toc_off;
        let key_area_start = toc_start + toc_len;
        let val_area_end = block.len() - if is_root { BTREE_INFO_LEN } else { 0 };
        if key_area_start > val_area_end {
            return Err(corrupt("table of contents runs past the node"));
        }
        let entry_size = if flags & BTNODE_FIXED_KV_SIZE != 0 { 4 } else { 8 };
        if nkeys.checked_mul(entry_size).map_or(true, |n| n > toc_len) {
            return Err(corrupt("more keys than the table of contents holds"));
        }
        Ok(Node { block, flags, level, nkeys, toc_start, key_area_start, val_area_end })
    }

    pub fn is_root(&self) -> bool {
        self.flags & BTNODE_ROOT != 0
    }

    pub fn is_leaf(&self) -> bool {
        self.flags & BTNODE_LEAF != 0
    }

    pub fn nkeys(&self) -> usize {
        self.nkeys
    }

    /// Key and value of entry `i`. `key_size` and `val_size` are the tree's sizes,
    /// used only by fixed-size nodes.
    pub fn entry(&self, i: usize, key_size: usize, val_size: usize) -> Result<(&[u8], &[u8])> {
        if i >= self.nkeys {
            return Err(corrupt("entry index out of range"));
        }
        let (k_off, k_len, v_off, v_len) = if self.flags & BTNODE_FIXED_KV_SIZE != 0 {
            let at = self.toc_start + 4 * i;
            let v_len = if self.is_leaf() { val_size } else { 8 };
            (u16_at(&self.block, at), key_size, u16_at(&self.block, at + 2), v_len)
        } else {
            let at = self.toc_start + 8 * i;
            (
                u16_at(&self.block, at),
                u16_at(&self.block, at + 2) as usize,
                u16_at(&self.block, at + 4),
                u16_at(&self.block, at + 6) as usize,
            )
        };
        if k_off == BTOFF_INVALID || v_off == BTOFF_INVALID {
            return Err(corrupt("entry without key or value"));
        }
        let key_start = self.key_area_start + k_off as usize;
        let key_end = key_start + k_len;
        let val_start = self
            .val_area_end
            .checked_sub(v_off as usize)
            .ok_or_else(|| corrupt("value offset out of range"))?;
        let val_end = val_start + v_len;
        if key_end > self.val_area_end || val_start < self.key_area_start || val_end > self.val_area_end
        {
            return Err(corrupt("entry out of bounds"));
        }
        Ok((&self.block[key_start..key_end], &self.block[val_start..val_end]))
    }
}

/// A tree: its root node and, for fixed-size nodes, the key and leaf-value sizes.
pub struct Tree {
    root: Node,
    key_size: usize,
    val_size: usize,
}

impl Tree {
    pub fn new(root: Node, key_size: usize, val_size: usize) -> Result<Tree> {
        if !root.is_root() {
            return Err(corrupt("tree root is not flagged as root"));
        }
        Ok(Tree { root, key_size, val_size })
    }
}

/// How a non-leaf value (a child object id) becomes a block address.
pub enum Children<'a> {
    /// The id is the block address.
    Physical,
    /// The id is virtual: resolve it through this object map at this transaction.
    Virtual(&'a Omap, u64),
}

/// Compares a stored key with the search target: `Less` when the stored key sorts
/// before the target.
pub type KeyCmp<'a> = &'a dyn Fn(&[u8]) -> Result<Ordering>;

/// A position in a tree: the path from the root to one leaf entry.
pub struct Cursor {
    stack: Vec<(Node, usize)>,
}

impl Cursor {
    pub fn entry<'a>(&'a self, tree: &Tree) -> Result<(&'a [u8], &'a [u8])> {
        let (node, i) = self.stack.last().ok_or_else(|| corrupt("exhausted cursor"))?;
        node.entry(*i, tree.key_size, tree.val_size)
    }

    /// Moves to the next entry in key order. Returns false at the end of the tree.
    pub fn advance(&mut self, c: &Container, tree: &Tree, children: &Children) -> Result<bool> {
        while let Some((node, i)) = self.stack.last_mut() {
            if *i + 1 < node.nkeys {
                *i += 1;
                descend_leftmost(c, tree, children, &mut self.stack)?;
                return Ok(true);
            }
            self.stack.pop();
        }
        Ok(false)
    }

    /// Moves to the previous entry in key order. Returns false at the start of the
    /// tree, leaving the cursor exhausted.
    pub fn retreat(&mut self, c: &Container, tree: &Tree, children: &Children) -> Result<bool> {
        while let Some((_, i)) = self.stack.last_mut() {
            if *i > 0 {
                *i -= 1;
                loop {
                    let (node, i) = self.stack.last().expect("stack is never empty here");
                    if node.is_leaf() {
                        return Ok(true);
                    }
                    let (_, value) = node.entry(*i, tree.key_size, tree.val_size)?;
                    let child = load_child(c, node, value, children)?;
                    let last = child.nkeys - 1;
                    self.stack.push((child, last));
                }
            }
            self.stack.pop();
        }
        Ok(false)
    }
}

fn load_child(c: &Container, parent: &Node, value: &[u8], children: &Children) -> Result<Node> {
    if value.len() < 8 {
        return Err(corrupt("child pointer too short"));
    }
    let oid = u64_at(value, 0);
    let (paddr, expected_oid) = match children {
        Children::Physical => (oid, oid),
        Children::Virtual(omap, xid) => (omap.lookup(c, oid, *xid)?.paddr, oid),
    };
    let block = c.read_object(paddr)?;
    let header = ObjectHeader::parse(&block);
    if header.oid != expected_oid {
        return Err(corrupt("child has the wrong object id"));
    }
    // Nothing in a checkpoint can have been written after it.
    if header.xid > c.xid() {
        return Err(corrupt("child is newer than the checkpoint"));
    }
    let child = Node::parse(block)?;
    if child.is_root() || child.nkeys == 0 || child.level + 1 != parent.level {
        return Err(corrupt("child does not fit under its parent"));
    }
    Ok(child)
}

fn descend_leftmost(
    c: &Container,
    tree: &Tree,
    children: &Children,
    stack: &mut Vec<(Node, usize)>,
) -> Result<()> {
    loop {
        let (node, i) = stack.last().expect("stack is never empty here");
        if node.is_leaf() {
            return Ok(());
        }
        let (_, value) = node.entry(*i, tree.key_size, tree.val_size)?;
        let child = load_child(c, node, value, children)?;
        stack.push((child, 0));
    }
}

/// Position of the last entry whose key is not greater than the target.
pub fn search_le(
    c: &Container,
    tree: &Tree,
    children: &Children,
    cmp: KeyCmp,
) -> Result<Option<Cursor>> {
    let mut stack: Vec<(Node, usize)> = Vec::new();
    let mut node = tree.root.clone();
    loop {
        // Entries are sorted: binary search for the first key greater than the target.
        let (mut lo, mut hi) = (0, node.nkeys);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let (key, _) = node.entry(mid, tree.key_size, tree.val_size)?;
            if cmp(key)? == Ordering::Greater {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        if lo == 0 {
            if stack.is_empty() {
                return Ok(None);
            }
            // Everything in this node is greater than the target, although its
            // parent's key is not: index keys may lag behind after deletions. The
            // answer is then the entry just before this node's first one.
            stack.push((node, 0));
            descend_leftmost(c, tree, children, &mut stack)?;
            let mut cursor = Cursor { stack };
            return Ok(cursor.retreat(c, tree, children)?.then_some(cursor));
        }
        let i = lo - 1;
        if node.is_leaf() {
            stack.push((node, i));
            return Ok(Some(Cursor { stack }));
        }
        let (_, value) = node.entry(i, tree.key_size, tree.val_size)?;
        let child = load_child(c, &node, value, children)?;
        stack.push((node, i));
        node = child;
    }
}

/// Position of the first entry whose key is not less than the target.
pub fn seek_ge(
    c: &Container,
    tree: &Tree,
    children: &Children,
    cmp: KeyCmp,
) -> Result<Option<Cursor>> {
    match search_le(c, tree, children, cmp)? {
        Some(mut cursor) => {
            let is_less = cmp(cursor.entry(tree)?.0)? == Ordering::Less;
            if is_less {
                if !cursor.advance(c, tree, children)? {
                    return Ok(None);
                }
                // The entry after the last smaller one cannot be smaller too.
                if cmp(cursor.entry(tree)?.0)? == Ordering::Less {
                    return Err(corrupt("keys are out of order"));
                }
            }
            Ok(Some(cursor))
        }
        None => {
            if tree.root.nkeys == 0 {
                return Ok(None);
            }
            let mut stack = vec![(tree.root.clone(), 0)];
            descend_leftmost(c, tree, children, &mut stack)?;
            Ok(Some(Cursor { stack }))
        }
    }
}
