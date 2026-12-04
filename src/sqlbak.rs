//! The database inside a native SQL Server backup: pages, system tables, user tables and their rows.
//!
//! The expanded backup ([`crate::mssqlbak`], [`crate::mtf`]) holds, in an `MQDA` stream per data file, the **allocated** 8 KiB
//! pages of that file in file order; each page header says which page it is. [`Backup`] indexes the pages, reads the
//! system base tables it needs (`sysschobjs`, `syscolpars`, `sysclsobjs`, `sysrowsets`, `sysallocunits`) the way the
//! engine of SQL Server lays them out, and then decodes the rows of any user table.
//!
//! What is decoded: fixed- and variable-length columns of the common types, NULLs, computed columns (which are not stored),
//! bit columns, identity properties, `xml`, and values stored off the row (large objects, row overflow). A value in a form
//! that is not read comes back as NULL and is counted, with the reason, in [`Rows::skipped`]. Pages that the allocation maps
//! (PFS) mark as free are not read: they can hold rows that were deleted.
use crate::decimal::Dec;
use crate::mssqlbak::Expanded;
use crate::mtf;
use crate::types::{DataType, DtKind, Value};
use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};

pub const PAGE: usize = 8192;
const MAX_SLOTS: usize = PAGE / 2;

type Res<T> = Result<T, String>;

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    b.get(o..o + 2).map(|x| u16::from_le_bytes([x[0], x[1]]))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    b.get(o..o + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()))
}
/// A record in a page: the bytes of the page and where the record starts.
struct Rec<'a> {
    p: &'a [u8],
    off: usize,
    /// offset of the column count, from the start of the record (the end of the fixed part)
    fl: usize,
    ncols: usize,
    nullbits: &'a [u8],
    nvar: usize,
    var_ends: usize,
    status: u8,
}

impl<'a> Rec<'a> {
    fn new(p: &'a [u8], off: usize) -> Option<Rec<'a>> {
        let status = *p.get(off)?;
        let fl = u16_at(p, off + 2)? as usize;
        if fl < 4 {
            return None;
        }
        let ncols = u16_at(p, off + fl)? as usize;
        let nb = ncols.div_ceil(8);
        let nullbits = p.get(off + fl + 2..off + fl + 2 + nb)?;
        let q = off + fl + 2 + nb;
        let nvar = if status & 0x20 != 0 { u16_at(p, q)? as usize } else { 0 };
        Some(Rec { p, off, fl, ncols, nullbits, nvar, var_ends: q + 2, status })
    }

    /// 0 primary, 1 forwarded, 2 forwarding stub, 3 index, 4 blob fragment, 5.. ghosts
    fn kind(&self) -> u8 {
        (self.status >> 1) & 7
    }

    fn is_null(&self, i: usize) -> bool {
        i >= self.ncols || self.nullbits.get(i / 8).is_some_and(|b| b >> (i % 8) & 1 != 0)
    }

    /// `n` bytes of the fixed part at `pos` (counted from the start of the fixed columns).
    fn fixed(&self, pos: usize, n: usize) -> Option<&'a [u8]> {
        if 4 + pos + n > self.fl {
            return None;
        }
        self.p.get(self.off + 4 + pos..self.off + 4 + pos + n)
    }

    fn fu32(&self, pos: usize) -> u32 {
        self.fixed(pos, 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).unwrap_or(0)
    }
    fn fu16(&self, pos: usize) -> u16 {
        self.fixed(pos, 2).map(|b| u16::from_le_bytes([b[0], b[1]])).unwrap_or(0)
    }
    fn fu64(&self, pos: usize) -> u64 {
        self.fixed(pos, 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).unwrap_or(0)
    }

    /// Variable-length column `i` (counting only variable columns): its bytes and whether it is a *complex* column (the
    /// high bit of its end offset), which holds a pointer to data stored elsewhere.
    fn var(&self, i: usize) -> Option<(&'a [u8], bool)> {
        if i >= self.nvar {
            return None;
        }
        let end_of = |k: usize| u16_at(self.p, self.var_ends + 2 * k);
        let start = if i == 0 { self.var_ends + 2 * self.nvar } else { self.off + (end_of(i - 1)? & 0x7FFF) as usize };
        let e = end_of(i)?;
        let end = self.off + (e & 0x7FFF) as usize;
        if end < start {
            return None;
        }
        Some((self.p.get(start..end)?, e & 0x8000 != 0))
    }
}

fn utf16(b: &[u8]) -> String {
    let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&u)
}

#[derive(Debug, Clone)]
pub struct ColMeta {
    pub colid: u32,
    pub name: String,
    pub xtype: u8,
    pub utype: u32,
    pub length: i16,
    pub prec: u8,
    pub scale: u8,
    pub status: u32,
    /// the engine's type for the column
    pub ty: DataType,
    pub nullable: bool,
    /// (seed, increment, last value)
    pub identity: Option<(i64, i64, i64)>,
    /// a computed column: its values are not stored in the row, unless it is persisted
    pub computed: bool,
    /// the expression of a computed column, as written
    pub definition: Option<String>,
    /// a computed column that is stored in the row
    pub persisted: bool,
}

/// An alias type: `CREATE TYPE schema.name FROM base [NOT] NULL`.
#[derive(Debug, Clone)]
pub struct AliasType {
    pub id: u32,
    pub schema: String,
    pub name: String,
    pub xtype: u8,
    pub length: i16,
    pub prec: u8,
    pub scale: u8,
    pub not_null: bool,
    /// the engine's type for the base type
    pub ty: DataType,
}

/// The full-text index of a table: the id of its key index (an index number of the table), the id of its catalog, and the
/// indexed columns (column id, language id).
#[derive(Debug, Clone)]
pub struct FullTextMeta {
    pub key_index: u32,
    pub catalog: u32,
    pub cols: Vec<(u32, i32)>,
}

/// A full-text catalog.
#[derive(Debug, Clone)]
pub struct FtCatalogMeta {
    pub id: u32,
    pub name: String,
    pub is_default: bool,
    pub accent_sensitive: bool,
}

#[derive(Debug, Clone)]
pub struct TableMeta {
    pub id: u32,
    pub schema: String,
    pub name: String,
    pub cols: Vec<ColMeta>,
    /// the object number and index number that the pages of the table's rows carry in their headers, and whether the
    /// table is clustered (rows come in key order)
    pub data: Option<(u32, u16, bool)>,
    /// the row count that the catalog states
    pub rows: u64,
    /// where each stored column is in the records, by column id (from `sysrscols`)
    pub locs: HashMap<u32, ColLoc>,
    /// clustered and nonclustered indexes, including the ones behind PRIMARY KEY and UNIQUE constraints
    pub indexes: Vec<IndexMeta>,
    /// XML indexes, primary ones first
    pub xml_indexes: Vec<XmlIndexMeta>,
    /// spatial indexes: (name, column id); their tessellation settings are not read
    pub spatial_indexes: Vec<(String, u32)>,
    /// indexes of other kinds (columnstore ...) as (name, type number); not read
    pub other_indexes: Vec<(String, u8)>,
    /// FOREIGN KEY constraints that this table holds
    pub foreign_keys: Vec<ForeignKey>,
    pub defaults: Vec<Constraint>,
    pub checks: Vec<Constraint>,
    pub fulltext: Option<FullTextMeta>,
}

type Key = (u8, u32, u32);

/// A view, procedure, function or trigger.
#[derive(Debug, Clone)]
pub struct ModuleMeta {
    pub id: u32,
    pub schema: String,
    pub name: String,
    /// the object type: `V ` view, `P ` procedure, `FN` scalar function, `IF` inline and `TF` multi-statement table
    /// function, `TR` trigger; `AF`, `FS`, `FT`, `PC`, `TA` are CLR objects
    pub kind: [u8; 2],
    /// for a trigger, the id of its table (0 for a database trigger)
    pub parent: u32,
    /// the `CREATE` statement; none for an encrypted object
    pub definition: Option<String>,
}

#[derive(Debug, Clone)]
pub struct XmlIndexMeta {
    pub name: String,
    /// the id of the xml column
    pub column: u32,
    pub primary: bool,
    /// a secondary index: `V` value, `P` path or `R` property
    pub secondary: Option<char>,
}

#[derive(Debug, Clone)]
pub struct IndexMeta {
    pub id: u32,
    pub name: String,
    pub clustered: bool,
    pub unique: bool,
    pub status: u32,
    /// the index behind a PRIMARY KEY constraint
    pub primary: bool,
    /// the index behind a UNIQUE constraint
    pub unique_constraint: bool,
    /// key columns in key order: (column id, descending)
    pub keys: Vec<(u32, bool)>,
    /// INCLUDE columns, as column ids
    pub included: Vec<u32>,
    /// the predicate of a filtered index
    pub filter: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ForeignKey {
    pub name: String,
    /// (column id in this table, column id in the referenced table), in key order
    pub columns: Vec<(u32, u32)>,
    /// the id of the referenced table
    pub ref_table: u32,
    /// `ON DELETE` and `ON UPDATE`, as `sys.foreign_keys` numbers them (see [`action_name`])
    pub on_delete: u8,
    pub on_update: u8,
    /// `NOCHECK CONSTRAINT`: the key is there and not enforced
    pub disabled: bool,
    /// status bits that are set and not understood
    pub unknown_flags: u32,
}

/// The words of a referential action: 0 no action, 1 cascade, 2 set null, 3 set default.
pub fn action_name(action: u8) -> &'static str {
    match action {
        1 => "CASCADE",
        2 => "SET NULL",
        3 => "SET DEFAULT",
        _ => "NO ACTION",
    }
}

// The bits of the status of a constraint (`sysschobjs.status`). The others that are known say nothing that a restore keeps:
// 0x4 the name was made by the system, 0x400 the constraint is not trusted (its rows were not all checked).
pub(crate) const CONSTRAINT_SYSTEM_NAMED: u32 = 0x4;
pub(crate) const CONSTRAINT_DISABLED: u32 = 0x100;
pub(crate) const CONSTRAINT_NOT_TRUSTED: u32 = 0x400;
/// two bits each for the actions of a foreign key
pub(crate) const FK_ON_UPDATE_SHIFT: u32 = 12;
pub(crate) const FK_ON_DELETE_SHIFT: u32 = 14;

/// A DEFAULT or CHECK constraint.
#[derive(Debug, Clone)]
pub struct Constraint {
    pub name: String,
    /// the column it belongs to (0 for a CHECK on the table)
    pub column: u32,
    /// the expression as written, including its outer parentheses
    pub definition: String,
    /// a CHECK constraint that is not enforced (`NOCHECK CONSTRAINT`)
    pub disabled: bool,
}

/// Where a column is in a record.
#[derive(Debug, Clone, Copy, Default)]
pub struct ColLoc {
    /// fixed-length columns: the position in the fixed part, counted after the 4-byte record header
    pub fixed: Option<usize>,
    /// variable-length columns: the index among the variable columns
    pub var: Option<usize>,
    /// the index of the column's bit in the null bitmap
    pub nullbit: usize,
    /// bit columns: the bit within the byte at `fixed`
    pub bitpos: Option<u8>,
}

#[derive(Debug, Default)]
pub struct Rows {
    pub rows: Vec<Vec<Value>>,
    /// values left NULL because they could not be read, per column name
    pub skipped: HashMap<String, Skip>,
}

/// The values of one column that could not be read.
#[derive(Debug, Default, Clone)]
pub struct Skip {
    pub count: u64,
    /// by cause: how many values, and an example (the bytes of a pointer and where it led; never the bytes of a value)
    pub causes: BTreeMap<String, (u64, String)>,
}

impl Skip {
    fn add(&mut self, why: Unread) {
        self.count += 1;
        let c = self.causes.entry(why.cause).or_insert((0, why.example));
        c.0 += 1;
    }

    /// The causes in words, the most frequent first.
    pub fn describe(&self) -> String {
        let mut v: Vec<(&String, &(u64, String))> = self.causes.iter().collect();
        v.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(b.0)));
        v.iter().map(|(cause, (n, ex))| if ex.is_empty() { format!("{} x {}", n, cause) } else { format!("{} x {} [for example {}]", n, cause, ex) }).collect::<Vec<_>>().join("; ")
    }
}

/// Why a value could not be read.
#[derive(Debug)]
struct Unread {
    cause: String,
    example: String,
}

impl Unread {
    fn new(cause: impl Into<String>) -> Unread {
        Unread { cause: cause.into(), example: String::new() }
    }
}

fn pointer_hex(b: &[u8]) -> String {
    let mut s = format!("{}-byte pointer 0x", b.len());
    for x in b.iter().take(36) {
        s.push_str(&format!("{:02X}", x));
    }
    if b.len() > 36 {
        s.push_str("...");
    }
    s
}

pub struct Backup<R: Read + Seek> {
    ex: Expanded<R>,
    /// (file id, page id) -> offset of the page in the expanded stream
    loc: HashMap<(u16, u32), u64>,
    /// (object, index) from the page header -> pages of type 1 (data) at level 0
    by_obj: HashMap<(u32, u16), Vec<u32>>,
    /// page -> (previous page, next page), for the pages in `by_obj`
    links: HashMap<u32, (u32, u32)>,
    /// the ids of the data files that have pages in the backup
    files: HashSet<u16>,
    pub db_name: String,
    schemas: HashMap<u32, String>,
}

fn page_ok(p: &[u8]) -> bool {
    // header version 1, a known page type, a plausible slot count; some runs of pages look like noise
    p.len() >= 96 && p[0] == 1 && matches!(p[1], 1 | 2 | 3 | 4 | 7 | 8 | 9 | 10 | 11 | 13 | 15 | 16 | 17) && u16_at(p, 22).is_some_and(|n| (n as usize) <= MAX_SLOTS)
}

/// Pages that one PFS page covers: the first is page 1 of the file, then every 8088th page.
const PFS_SPAN: u32 = 8088;
const PFS_PAGE: u8 = 11;
/// Where the bytes of a PFS page start (after the page header and the record header), one per page.
const PFS_BYTES: usize = 100;
const PFS_ALLOCATED: u8 = 0x40;

// the object numbers of the system base tables whose records are read
const SYSALLOCUNITS: u32 = 7;
const SYSROWSETS: u32 = 5;
const SYSSCHOBJS: u32 = 34;
const SYSCOLPARS: u32 = 41;
const SYSCLSOBJS: u32 = 64;
const SYSRSCOLS: u32 = 3;
const SYSISCOLS: u32 = 55;
const SYSIDXSTATS: u32 = 54;
const SYSOBJVALUES: u32 = 60;
const SYSFTINDS: u32 = 25;
const SYSSINGLEOBJREFS: u32 = 74;
const SYSXPROPS: u32 = 49;
const SYSSCALARTYPES: u32 = 50;

impl<R: Read + Seek> Backup<R> {
    /// Index the pages of a backup whose container has been opened.
    pub fn open(mut ex: Expanded<R>) -> Res<Backup<R>> {
        let scan = mtf::scan(&mut ex).map_err(|e| e.to_string())?;
        if let Some(p) = &scan.problem {
            return Err(format!("the backup's stream is damaged: {}", p));
        }
        let mut loc = HashMap::new();
        let mut by_obj: HashMap<(u32, u16), Vec<u32>> = HashMap::new();
        let mut links = HashMap::new();
        for b in scan.blocks.iter().filter(|b| &b.kind == b"MSDA") {
            for s in b.streams.iter().filter(|s| &s.id == b"MQDA" && s.len > 2) {
                let n = (s.len - 2) / PAGE as u64;
                let mut page = vec![0u8; PAGE];
                for k in 0..n {
                    let at = s.data_at + 2 + k * PAGE as u64;
                    ex.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
                    ex.read_exact(&mut page).map_err(|e| e.to_string())?;
                    let (Some(pid), Some(fid)) = (u32_at(&page, 32), u16_at(&page, 36)) else { continue };
                    if fid == 0 || !page_ok(&page) {
                        continue;
                    }
                    loc.insert((fid, pid), at);
                    if page[1] == 1 && page[3] == 0 && fid == 1 {
                        let obj = u32_at(&page, 24).unwrap_or(0);
                        let idx = u16_at(&page, 6).unwrap_or(0);
                        by_obj.entry((obj, idx)).or_default().push(pid);
                        links.insert(pid, (u32_at(&page, 8).unwrap_or(0), u32_at(&page, 16).unwrap_or(0)));
                    }
                }
            }
        }
        if loc.is_empty() {
            return Err("the backup holds no database pages".to_string());
        }
        for v in by_obj.values_mut() {
            v.sort_unstable();
        }
        let files = loc.keys().map(|k| k.0).collect();
        let mut b = Backup { ex, loc, by_obj, links, files, db_name: String::new(), schemas: HashMap::new() };
        b.drop_free_pages()?;
        b.read_boot()?;
        b.read_schemas()?;
        Ok(b)
    }

    /// Number of pages indexed.
    pub fn page_count(&self) -> usize {
        self.loc.len()
    }

    /// A backup holds whole extents, so it can hold pages that are no longer allocated. Their headers still name the table
    /// they belonged to and their records are the rows of before, so they are taken out of the pages of the objects. A page
    /// whose PFS page is not in the backup is kept.
    fn drop_free_pages(&mut self) -> Res<()> {
        let mut maps: HashMap<u32, Option<Vec<u8>>> = HashMap::new();
        let all: Vec<u32> = self.by_obj.values().flatten().copied().collect();
        let mut free = HashSet::new();
        for pid in all {
            let base = pid - pid % PFS_SPAN;
            if let std::collections::hash_map::Entry::Vacant(slot) = maps.entry(base) {
                let id = base.max(1);
                let map = if self.loc.contains_key(&(1, id)) { Some(self.page(id)?).filter(|p| p[1] == PFS_PAGE) } else { None };
                slot.insert(map);
            }
            let byte = maps[&base].as_ref().and_then(|m| m.get(PFS_BYTES + (pid % PFS_SPAN) as usize));
            if byte.is_some_and(|b| b & PFS_ALLOCATED == 0) {
                free.insert(pid);
            }
        }
        if !free.is_empty() {
            for v in self.by_obj.values_mut() {
                v.retain(|p| !free.contains(p));
            }
            self.links.retain(|p, _| !free.contains(p));
        }
        Ok(())
    }

    fn page(&mut self, pid: u32) -> Res<Vec<u8>> {
        self.file_page(1, pid)
    }

    fn file_page(&mut self, file: u16, pid: u32) -> Res<Vec<u8>> {
        let at = *self.loc.get(&(file, pid)).ok_or_else(|| format!("page {}:{} is not in the backup", file, pid))?;
        let mut p = vec![0u8; PAGE];
        self.ex.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        self.ex.read_exact(&mut p).map_err(|e| e.to_string())?;
        Ok(p)
    }

    fn slots(p: &[u8]) -> Vec<usize> {
        let n = u16_at(p, 22).unwrap_or(0) as usize;
        (0..n.min(MAX_SLOTS)).filter_map(|s| u16_at(p, PAGE - 2 * (s + 1))).map(|o| o as usize).collect()
    }

    /// The pages of an allocation unit; for a clustered one in key order, found by following the links between leaf pages.
    fn leaf_pages(&self, obj: u32, idx: u16, clustered: bool) -> Vec<u32> {
        let Some(pids) = self.by_obj.get(&(obj, idx)) else { return vec![] };
        if !clustered {
            return pids.clone();
        }
        let set: std::collections::HashSet<u32> = pids.iter().copied().collect();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::with_capacity(pids.len());
        for &start in pids {
            // a chain starts at a page whose previous page is not one of the unit's pages
            if self.links.get(&start).is_some_and(|l| set.contains(&l.0)) {
                continue;
            }
            let mut pid = start;
            while set.contains(&pid) && seen.insert(pid) {
                out.push(pid);
                pid = self.links.get(&pid).map(|l| l.1).unwrap_or(0);
            }
        }
        // pages that are in no chain (a cycle or a damaged link) still come out
        out.extend(pids.iter().copied().filter(|p| !seen.contains(p)));
        out
    }

    /// Call `f` with every primary record of the pages of a system table.
    fn each_record(&mut self, obj: u32, idx: u16, clustered: bool, f: &mut dyn FnMut(&Rec)) -> Res<()> {
        for pid in self.leaf_pages(obj, idx, clustered) {
            let p = self.page(pid)?;
            for off in Self::slots(&p) {
                if let Some(r) = Rec::new(&p, off) {
                    if matches!(r.kind(), 0 | 1) {
                        f(&r);
                    }
                }
            }
        }
        Ok(())
    }

    fn read_boot(&mut self) -> Res<()> {
        let p = self.page(9)?;
        if p[1] != 13 {
            return Err("page 9 is not the boot page".to_string());
        }
        let raw = p.get(0x94..0x94 + 256).ok_or("the boot page is short")?;
        let name = utf16(raw);
        self.db_name = name.split(|c| c == '\0' || c == '\u{2020}').next().unwrap_or("").trim().to_string();
        Ok(())
    }

    fn read_schemas(&mut self) -> Res<()> {
        let mut out = HashMap::new();
        // sysclsobjs: class tinyint, id int, status int, type char(2), intprop int, created, modified; then the name
        self.each_record(SYSCLSOBJS, 1, true, &mut |r| {
            if r.fixed(0, 1).is_some_and(|c| c[0] == 50) {
                if let Some((n, false)) = r.var(0) {
                    out.insert(r.fu32(1), utf16(n));
                }
            }
        })?;
        if out.is_empty() {
            return Err("the backup has no schemas (sysclsobjs could not be read)".to_string());
        }
        self.schemas = out;
        Ok(())
    }

    /// Every user table with its columns and where its rows are.
    pub fn tables(&mut self) -> Res<Vec<TableMeta>> {
        // objects: id int, nsid int, nsclass tinyint, status int, type char(2), pid, pclass, intprop, created, modified; name
        let mut tables: Vec<TableMeta> = vec![];
        // (id, type, parent table, status, intprop, name) of DEFAULT, CHECK and FOREIGN KEY constraints
        let mut cons: Vec<(u32, [u8; 2], u32, u32, u32, String)> = vec![];
        self.each_record(SYSSCHOBJS, 1, true, &mut |r| {
            if r.fixed(13, 2) == Some(b"U ") {
                let name = r.var(0).map(|(n, _)| utf16(n)).unwrap_or_default();
                tables.push(TableMeta {
                    id: r.fu32(0),
                    schema: r.fu32(4).to_string(),
                    name,
                    cols: vec![],
                    data: None,
                    rows: 0,
                    locs: HashMap::new(),
                    indexes: vec![],
                    xml_indexes: vec![],
                    spatial_indexes: vec![],
                    other_indexes: vec![],
                    foreign_keys: vec![],
                    defaults: vec![],
                    checks: vec![],
                    fulltext: None,
                });
            } else if let Some(ty @ (b"D " | b"C " | b"F ")) = r.fixed(13, 2) {
                // status int @9, pid @15, intprop @20 (the column of a default or column check)
                let name = r.var(0).map(|(n, _)| utf16(n)).unwrap_or_default();
                cons.push((r.fu32(0), [ty[0], ty[1]], r.fu32(15), r.fu32(9), r.fu32(20), name));
            }
        })?;
        for t in &mut tables {
            let nsid: u32 = t.schema.parse().unwrap_or(0);
            t.schema = self.schemas.get(&nsid).cloned().unwrap_or_else(|| "dbo".to_string());
        }
        let mut by_id: HashMap<u32, usize> = HashMap::new();
        for (i, t) in tables.iter().enumerate() {
            by_id.insert(t.id, i);
        }
        // columns: id int, number smallint, colid int, xtype tinyint, utype int, length smallint, prec tinyint, scale tinyint,
        // collationid int, status int, maxinrow smallint, xmlns int, dflt int, chk int; name, idtval
        let mut cols: Vec<(usize, ColMeta)> = vec![];
        self.each_record(SYSCOLPARS, 1, true, &mut |r| {
            let Some(&ti) = by_id.get(&r.fu32(0)) else { return };
            let xtype = r.fixed(10, 1).map(|b| b[0]).unwrap_or(0);
            let (length, prec, scale) = (r.fu16(15) as i16, r.fixed(17, 1).map(|b| b[0]).unwrap_or(0), r.fixed(18, 1).map(|b| b[0]).unwrap_or(0));
            let status = r.fu32(23);
            let identity = r.var(1).and_then(|(b, _)| identity_of(b, xtype));
            cols.push((
                ti,
                ColMeta {
                    colid: r.fu32(6),
                    name: r.var(0).map(|(n, _)| utf16(n)).unwrap_or_default(),
                    xtype,
                    utype: r.fu32(11),
                    length,
                    prec,
                    scale,
                    status,
                    ty: col_type(xtype, length, prec, scale, r.fu32(11)),
                    nullable: status & 1 == 0,
                    identity,
                    computed: status & 0x80 != 0,
                    definition: None,
                    persisted: false,
                },
            ));
        })?;
        for (ti, c) in cols {
            tables[ti].cols.push(c);
        }
        for t in &mut tables {
            t.cols.sort_by_key(|c| c.colid);
        }
        // where the rows are: sysrowsets (idmajor = the object) -> sysallocunits (ownerid = the rowset)
        let mut rowsets: HashMap<u64, (u32, u32, u64)> = HashMap::new(); // rowsetid -> (idmajor, idminor, rcrows)
        self.each_record(SYSROWSETS, 0, false, &mut |r| {
            rowsets.insert(r.fu64(0), (r.fu32(9), r.fu32(13), r.fu64(27)));
        })?;
        let mut units: HashMap<u64, Vec<(u8, u64)>> = HashMap::new(); // ownerid -> (type, auid)
        self.each_record(SYSALLOCUNITS, 0, false, &mut |r| {
            let ty = r.fixed(8, 1).map(|b| b[0]).unwrap_or(0);
            units.entry(r.fu64(9)).or_default().push((ty, r.fu64(0)));
        })?;
        for t in &mut tables {
            for (rs, &(major, minor, rc)) in &rowsets {
                if major != t.id || minor > 1 {
                    continue;
                }
                t.rows += rc;
                if let Some(&(_, auid)) = units.get(rs).and_then(|v| v.iter().find(|u| u.0 == 1)) {
                    t.data = Some((((auid >> 16) & 0xFFFF_FFFF) as u32, (auid >> 48) as u16, minor == 1));
                }
            }
        }
        // the physical layout: sysrscols (rowset -> column -> offset, null bit, bit position); rscolid, the second column, is
        // the column id of syscolpars. A rowset lists the columns that are stored: not the computed columns, except the
        // persisted ones.
        let mut rs_cols: HashMap<u64, HashMap<u32, ColLoc>> = HashMap::new();
        self.each_record(SYSRSCOLS, 0, false, &mut |r| {
            let (off, nullbit) = (r.fu32(40) as u16, r.fu32(44) as u16);
            let loc = if off >= 0xFF00 {
                ColLoc { fixed: None, var: Some((0xFFFFu16 - off) as usize), nullbit: (nullbit as usize).saturating_sub(1), bitpos: None }
            } else {
                ColLoc { fixed: (off as usize).checked_sub(4), var: None, nullbit: (nullbit as usize).saturating_sub(1), bitpos: Some(r.fu16(48) as u8) }
            };
            rs_cols.entry(r.fu64(0)).or_default().insert(r.fu32(8), loc);
        })?;
        // sysiscols: idmajor int, idminor int, subid int, status int, intprop int (the column id), tinyprop1 (the position in
        // the key, 0 when the column is not a key column), ...
        // (table, index) -> (subid, status, position in the key, column id); status 0x10 marks an INCLUDE column, 0x4 a
        // descending key column
        let mut iscols: HashMap<(u32, u32), Vec<(u32, u32, u8, u32)>> = HashMap::new();
        self.each_record(SYSISCOLS, 1, true, &mut |r| {
            let pos = r.fixed(20, 1).map(|b| b[0]).unwrap_or(0);
            iscols.entry((r.fu32(0), r.fu32(4))).or_default().push((r.fu32(8), r.fu32(12), pos, r.fu32(16)));
        })?;
        for t in &mut tables {
            let Some((_, _, clustered)) = t.data else { continue };
            // the rowset that holds the data
            let rs = rowsets.iter().find(|(rs, v)| v.0 == t.id && v.1 == if clustered { 1 } else { 0 } && units.get(*rs).is_some_and(|u| u.iter().any(|x| x.0 == 1))).map(|(rs, _)| *rs);
            let Some(layout) = rs.and_then(|rs| rs_cols.get(&rs)) else { continue };
            for c in &mut t.cols {
                if let Some(loc) = layout.get(&c.colid) {
                    t.locs.insert(c.colid, *loc);
                    c.persisted = c.computed;
                }
            }
        }
        self.read_keys(&mut tables, &by_id, &iscols, &cons)?;
        tables.sort_by(|a, b| (a.schema.as_str(), a.name.as_str()).cmp(&(b.schema.as_str(), b.name.as_str())));
        Ok(tables)
    }

    /// The text values of `sysobjvalues` (valclass tinyint, objid int, subobjid int, valnum int, value sql_variant, imageval
    /// image) for which `accept(class, objid)` is true: the pieces of each (class, objid, subobjid) by valnum.
    fn object_values(&mut self, accept: &dyn Fn(u8, u32) -> bool) -> Res<HashMap<Key, std::collections::BTreeMap<u32, Vec<u8>>>> {
        let mut pieces: HashMap<Key, std::collections::BTreeMap<u32, Vec<u8>>> = HashMap::new();
        let mut pending: Vec<(Key, u32, Vec<u8>)> = vec![];
        self.each_record(SYSOBJVALUES, 1, true, &mut |r| {
            let Some(class) = r.fixed(0, 1).map(|c| c[0]) else { return };
            let id = r.fu32(1);
            if !accept(class, id) {
                return;
            }
            let key = (class, id, r.fu32(5));
            match r.var(1) {
                Some((b, false)) => {
                    pieces.entry(key).or_default().insert(r.fu32(9), b.to_vec());
                }
                Some((b, true)) => pending.push((key, r.fu32(9), b.to_vec())),
                None => {}
            }
        })?;
        // a text with a piece that cannot be read is left out as a whole: a part of it must not pass for the whole
        let mut broken = HashSet::new();
        for (key, n, ptr) in pending {
            match self.lob(&ptr) {
                Ok(b) => {
                    pieces.entry(key).or_default().insert(n, b);
                }
                Err(_) => {
                    broken.insert(key);
                }
            }
        }
        pieces.retain(|k, _| !broken.contains(k));
        Ok(pieces)
    }

    /// Views, procedures, functions and triggers of the user schemas, with their definitions (the whole `CREATE` statement).
    pub fn modules(&mut self) -> Res<Vec<ModuleMeta>> {
        let mut found: Vec<ModuleMeta> = vec![];
        // objects: id @0, nsid @4, type @13, pid @15 (for a trigger, its table)
        self.each_record(SYSSCHOBJS, 1, true, &mut |r| {
            if let Some(ty @ (b"V " | b"P " | b"FN" | b"IF" | b"TF" | b"TR" | b"AF" | b"FS" | b"FT" | b"PC" | b"TA")) = r.fixed(13, 2) {
                found.push(ModuleMeta {
                    id: r.fu32(0),
                    schema: r.fu32(4).to_string(),
                    name: r.var(0).map(|(n, _)| utf16(n)).unwrap_or_default(),
                    kind: [ty[0], ty[1]],
                    parent: r.fu32(15),
                    definition: None,
                });
            }
        })?;
        for m in &mut found {
            m.schema = self.schemas.get(&m.schema.parse().unwrap_or(0)).cloned().unwrap_or_else(|| "dbo".to_string());
        }
        found.retain(|m| m.schema != "sys" && m.schema != "INFORMATION_SCHEMA");
        let ids: std::collections::HashSet<u32> = found.iter().map(|m| m.id).collect();
        let pieces = self.object_values(&|class, id| class == 1 && ids.contains(&id))?;
        for m in &mut found {
            // the first (lowest) procedure number
            let first = pieces.keys().filter(|k| k.1 == m.id).map(|k| k.2).min();
            if let Some(p) = first.and_then(|sub| pieces.get(&(1, m.id, sub))) {
                m.definition = Some(sql_text(&p.values().flatten().copied().collect::<Vec<u8>>()));
            }
        }
        found.sort_by_key(|m| m.id);
        Ok(found)
    }

    /// The alias types (`CREATE TYPE ... FROM`): `sysscalartypes` (id int, schid int, xtype tinyint, length smallint, prec tinyint,
    /// scale tinyint, collationid int, status int, ...; name). The system types have ids below 257, and `sysname` (256) is in `sys`.
    /// A column of such a type has the type's id as its `utype`.
    pub fn alias_types(&mut self) -> Res<Vec<AliasType>> {
        let mut out: Vec<AliasType> = vec![];
        self.each_record(SYSSCALARTYPES, 1, true, &mut |r| {
            let id = r.fu32(0);
            if id <= 256 {
                return;
            }
            let (xtype, length, prec, scale) = (r.fixed(8, 1).map(|b| b[0]).unwrap_or(0), r.fixed(9, 2).map(|b| i16::from_le_bytes([b[0], b[1]])).unwrap_or(0), r.fixed(11, 1).map(|b| b[0]).unwrap_or(0), r.fixed(12, 1).map(|b| b[0]).unwrap_or(0));
            out.push(AliasType {
                id,
                schema: r.fu32(4).to_string(),
                name: r.var(0).map(|(n, _)| utf16(n)).unwrap_or_default(),
                xtype,
                length,
                prec,
                scale,
                not_null: r.fu32(17) & 1 != 0,
                ty: col_type(xtype, length, prec, scale, 0),
            });
        })?;
        for t in &mut out {
            t.schema = self.schemas.get(&t.schema.parse().unwrap_or(0)).cloned().unwrap_or_else(|| "dbo".to_string());
        }
        out.retain(|t| t.schema != "sys");
        out.sort_by_key(|t| t.id);
        Ok(out)
    }

    /// What the backup holds, by kind, outside the system schemas: the `type` of each row of `sysschobjs` (`U ` table, `V ` view,
    /// `SO` sequence, `SN` synonym, `TT` table type, `D ` default, `PK` ...), the `class` of each row of `sysclsobjs` (32 full-text
    /// catalog, 50 schema, 51 user or role ... as far as known), and the rows of `sysxprops` (extended properties). For a report of
    /// what a restore leaves out.
    pub fn inventory(&mut self) -> Res<Vec<(String, usize)>> {
        let mut types: std::collections::BTreeMap<String, usize> = Default::default();
        let mut rows: Vec<(u32, [u8; 2], u32, String)> = vec![];
        self.each_record(SYSSCHOBJS, 1, true, &mut |r| {
            if let Some(ty) = r.fixed(13, 2) {
                rows.push((r.fu32(4), [ty[0], ty[1]], r.fu32(0), r.var(0).map(|(n, _)| utf16(n)).unwrap_or_default()));
            }
        })?;
        for (nsid, ty, _id, _name) in rows {
            let schema = self.schemas.get(&nsid).cloned().unwrap_or_default();
            if schema == "sys" || schema == "INFORMATION_SCHEMA" {
                continue;
            }
            *types.entry(format!("object {}", String::from_utf8_lossy(&ty).trim_end())).or_default() += 1;
        }
        let mut classes: std::collections::BTreeMap<u8, Vec<String>> = Default::default();
        self.each_record(SYSCLSOBJS, 1, true, &mut |r| {
            if let Some(c) = r.fixed(0, 1) {
                classes.entry(c[0]).or_default().push(r.var(0).map(|(n, _)| utf16(n)).unwrap_or_default());
            }
        })?;
        for (c, names) in classes {
            let shown: Vec<&str> = names.iter().take(4).map(|n| n.as_str()).collect();
            types.insert(format!("class {} ({}{})", c, shown.join(", "), if names.len() > 4 { ", ..." } else { "" }), names.len());
        }
        let mut props = 0usize;
        self.each_record(SYSXPROPS, 1, true, &mut |_| props += 1)?;
        if props > 0 {
            types.insert("extended properties".into(), props);
        }
        Ok(types.into_iter().collect())
    }

    /// Full-text indexes: `sysftinds` (id int, indid int, status int ...: the table and the number of its key index), the columns
    /// and their languages in `sysobjvalues` class 42 (objid the table, subobjid the column id, valnum the language id), and
    /// the catalog in `syssingleobjrefs` class 39 (depid the table, indepid the id of the catalog in `sysclsobjs` class 32).
    fn read_fulltext(&mut self, tables: &mut [TableMeta], by_id: &HashMap<u32, usize>) -> Res<()> {
        let mut inds: Vec<(u32, u32)> = vec![];
        self.each_record(SYSFTINDS, 1, true, &mut |r| inds.push((r.fu32(0), r.fu32(4))))?;
        if inds.is_empty() {
            return Ok(());
        }
        let mut cols: HashMap<u32, Vec<(u32, i32)>> = HashMap::new();
        self.each_record(SYSOBJVALUES, 1, true, &mut |r| {
            if r.fixed(0, 1).is_some_and(|c| c[0] == 42) {
                cols.entry(r.fu32(1)).or_default().push((r.fu32(5), r.fu32(9) as i32));
            }
        })?;
        let mut cats: HashMap<u32, u32> = HashMap::new();
        self.each_record(SYSSINGLEOBJREFS, 1, true, &mut |r| {
            if r.fixed(0, 1).is_some_and(|c| c[0] == 39) {
                cats.insert(r.fu32(1), r.fu32(9));
            }
        })?;
        for (tid, key_index) in inds {
            let Some(&ti) = by_id.get(&tid) else { continue };
            let mut c = cols.remove(&tid).unwrap_or_default();
            c.sort_unstable();
            tables[ti].fulltext = Some(FullTextMeta { key_index, catalog: cats.get(&tid).copied().unwrap_or(0), cols: c });
        }
        Ok(())
    }

    /// The full-text catalogs: `sysclsobjs` class 32 (the status has 0x1 for the default catalog and 0x2 for accent sensitivity;
    /// both read from one sample, where both are set).
    pub fn ft_catalogs(&mut self) -> Res<Vec<FtCatalogMeta>> {
        let mut out = vec![];
        self.each_record(SYSCLSOBJS, 1, true, &mut |r| {
            if r.fixed(0, 1).is_some_and(|c| c[0] == 32) {
                let status = r.fu32(5);
                out.push(FtCatalogMeta { id: r.fu32(1), name: r.var(0).map(|(n, _)| utf16(n)).unwrap_or_default(), is_default: status & 1 != 0, accent_sensitive: status & 2 != 0 });
            }
        })?;
        Ok(out)
    }

    /// Indexes, foreign keys, defaults and checks of the tables.
    fn read_keys(
        &mut self,
        tables: &mut [TableMeta],
        by_id: &HashMap<u32, usize>,
        iscols: &HashMap<(u32, u32), Vec<(u32, u32, u8, u32)>>,
        cons: &[(u32, [u8; 2], u32, u32, u32, String)],
    ) -> Res<()> {
        // sysidxstats: id int, indid int, status int, intprop int, fillfact tinyint, type tinyint, ...; name.
        // type 1 clustered, 2 nonclustered, 0 a heap or the statistics of a column, others XML, spatial, columnstore ...;
        // status 0x8 unique, 0x20 PRIMARY KEY, 0x40 UNIQUE constraint
        // type 3 is an XML index; its tinyprop (byte 18) is 0 for a primary one and the letter of the kind (V, P, R) for a
        // secondary one, and its column is in sysiscols
        let mut idxs: Vec<(u32, u32, u32, u8, String, u8)> = vec![];
        self.each_record(SYSIDXSTATS, 1, true, &mut |r| {
            let ty = r.fixed(17, 1).map(|b| b[0]).unwrap_or(0);
            let kind = r.fixed(18, 1).map(|b| b[0]).unwrap_or(0);
            idxs.push((r.fu32(0), r.fu32(4), r.fu32(8), ty, r.var(0).map(|(n, _)| utf16(n)).unwrap_or_default(), kind));
        })?;
        for (tid, indid, status, ty, name, kind) in idxs {
            let Some(&ti) = by_id.get(&tid) else { continue };
            match ty {
                0 => {}
                1 | 2 => {
                    let mut cols = iscols.get(&(tid, indid)).cloned().unwrap_or_default();
                    cols.sort_unstable();
                    let mut keys: Vec<(u8, u32, bool)> = cols.iter().filter(|c| c.1 & 0x10 == 0 && c.2 > 0).map(|c| (c.2, c.3, c.1 & 0x4 != 0)).collect();
                    keys.sort_unstable();
                    let included = cols.iter().filter(|c| c.1 & 0x10 != 0).map(|c| c.3).collect();
                    tables[ti].indexes.push(IndexMeta {
                        id: indid,
                        name,
                        clustered: ty == 1,
                        unique: status & 0x8 != 0,
                        status,
                        primary: status & 0x20 != 0,
                        unique_constraint: status & 0x40 != 0,
                        keys: keys.into_iter().map(|k| (k.1, k.2)).collect(),
                        included,
                        filter: None,
                    });
                }
                3 => {
                    let column = iscols.get(&(tid, indid)).and_then(|c| c.first()).map(|c| c.3).unwrap_or(0);
                    tables[ti].xml_indexes.push(XmlIndexMeta { name, column, primary: kind == 0, secondary: if kind == 0 { None } else { Some(kind as char) } });
                }
                4 => {
                    let column = iscols.get(&(tid, indid)).and_then(|c| c.first()).map(|c| c.3).unwrap_or(0);
                    tables[ti].spatial_indexes.push((name, column));
                }
                other => tables[ti].other_indexes.push((name, other)),
            }
        }
        self.read_fulltext(tables, by_id)?;
        for t in tables.iter_mut() {
            t.indexes.sort_by_key(|i| i.id);
            // primary XML indexes before the secondary ones; the order of the catalog otherwise
            t.xml_indexes.sort_by_key(|x| !x.primary);
        }
        // definitions of defaults and checks: sysobjvalues (valclass tinyint = 1, objid int, subobjid int, valnum int,
        // value sql_variant, imageval image), the text in 8-bit characters, in pieces by valnum
        let want: std::collections::HashSet<u32> = cons.iter().filter(|c| c.1 != *b"F ").map(|c| c.0).collect();
        // class 1 is the definition of a default or check (objid), class 2 that of a computed column (objid the table,
        // subobjid the column), class 5 that of a filtered index (objid the table, subobjid the index id)
        let pieces = self.object_values(&|class, id| match class {
            1 => want.contains(&id),
            2 => by_id.contains_key(&id),
            66 => by_id.contains_key(&id),
            _ => false,
        })?;
        let text = |key: Key| -> Option<String> { pieces.get(&key).map(|p| sql_text(&p.values().flatten().copied().collect::<Vec<u8>>())) };
        let definition = |id: u32| text((1, id, 0));
        for t in tables.iter_mut() {
            let tid = t.id;
            for c in t.cols.iter_mut().filter(|c| c.computed) {
                c.definition = text((2, tid, c.colid));
            }
            for ix in &mut t.indexes {
                if ix.status & 0x20000 != 0 {
                    ix.filter = text((66, tid, ix.id));
                }
            }
        }
        // foreign key columns: syssingleobjrefs (class tinyint, depid int, depsubid int, indepid int, indepsubid int, status);
        // class 27: the referenced table, 28: the n-th column of the key in the referencing table, 29: in the referenced table
        let mut refs: HashMap<u32, (u32, Vec<(u32, u32)>, Vec<(u32, u32)>)> = HashMap::new();
        self.each_record(SYSSINGLEOBJREFS, 1, true, &mut |r| {
            let Some(class) = r.fixed(0, 1).map(|b| b[0]) else { return };
            let e = refs.entry(r.fu32(1)).or_default();
            match class {
                27 => e.0 = r.fu32(9),
                28 => e.1.push((r.fu32(5), r.fu32(13))),
                29 => e.2.push((r.fu32(5), r.fu32(13))),
                _ => {}
            }
        })?;
        for (id, ty, pid, status, col, name) in cons {
            let Some(&ti) = by_id.get(pid) else { continue };
            match ty {
                b"F " => {
                    let Some((ref_table, mut child, mut parent)) = refs.get(id).cloned() else { continue };
                    child.sort_unstable();
                    parent.sort_unstable();
                    if ref_table == 0 || child.is_empty() || child.len() != parent.len() {
                        continue;
                    }
                    tables[ti].foreign_keys.push(ForeignKey {
                        name: name.clone(),
                        columns: child.iter().zip(&parent).map(|(c, p)| (c.1, p.1)).collect(),
                        ref_table,
                        on_delete: (status >> FK_ON_DELETE_SHIFT & 3) as u8,
                        on_update: (status >> FK_ON_UPDATE_SHIFT & 3) as u8,
                        disabled: status & CONSTRAINT_DISABLED != 0,
                        unknown_flags: status & !(3 << FK_ON_DELETE_SHIFT | 3 << FK_ON_UPDATE_SHIFT | CONSTRAINT_DISABLED | CONSTRAINT_NOT_TRUSTED | CONSTRAINT_SYSTEM_NAMED),
                    });
                }
                b"D " => {
                    if let Some(d) = definition(*id) {
                        tables[ti].defaults.push(Constraint { name: name.clone(), column: *col, definition: d, disabled: false });
                    }
                }
                _ => {
                    if let Some(d) = definition(*id) {
                        tables[ti].checks.push(Constraint { name: name.clone(), column: *col, definition: d, disabled: status & CONSTRAINT_DISABLED != 0 });
                    }
                }
            }
        }
        Ok(())
    }

    /// A large value stored outside its row, given the pointer in the row. A pointer of 16 bytes (`text`, `ntext`, `image`,
    /// and `(max)` types kept out of the row) holds a timestamp and the page, file and slot of a root in a text page. The
    /// longer ones, of large values (type 4) and of row overflow (type 2), have 12 bytes of header and then 12-byte links
    /// (cumulative size, page, file, slot). The bytes of the data fragments, in link order, are the value.
    fn lob(&mut self, ptr: &[u8]) -> Result<Vec<u8>, Unread> {
        let mut out = Vec::new();
        let done = if ptr.len() == 16 {
            let (page, file, slot) = (u32_at(ptr, 8).unwrap_or(0), u16_at(ptr, 12).unwrap_or(0), u16_at(ptr, 14).unwrap_or(0));
            self.lob_node(file, page, slot as usize, 0, &mut out)
        } else if ptr.len() >= 24 && (ptr.len() - 12).is_multiple_of(12) && matches!(ptr[0], 2 | 4) {
            ptr[12..].chunks_exact(12).try_for_each(|l| {
                let (page, file, slot) = (u32_at(l, 4).unwrap_or(0), u16_at(l, 8).unwrap_or(0), u16_at(l, 10).unwrap_or(0));
                self.lob_node(file, page, slot as usize, 0, &mut out)
            })
        } else {
            Err(Unread::new(format!("a pointer of type {} and {} bytes is not read", ptr.first().copied().unwrap_or(0), ptr.len())))
        };
        match done {
            Ok(()) => Ok(out),
            Err(why) => {
                let at = if why.example.is_empty() { String::new() } else { format!(", {}", why.example) };
                Err(Unread { cause: why.cause, example: format!("{}{}", pointer_hex(ptr), at) })
            }
        }
    }

    fn lob_node(&mut self, file: u16, page: u32, slot: usize, depth: u8, out: &mut Vec<u8>) -> Result<(), Unread> {
        let fail = |cause: String| Unread { cause, example: format!("page {}:{} slot {}", file, page, slot) };
        if depth > 6 {
            return Err(fail("the tree of a large value is too deep".into()));
        }
        let p = self.file_page(file, page).map_err(|_| fail("a page of a large value is not in the backup".into()))?;
        let cut = || fail("a record of a large value is cut short".into());
        let off = *Self::slots(&p).get(slot).ok_or_else(|| fail("a slot of a large value is not on its page".into()))?;
        let len = u16_at(&p, off + 2).ok_or_else(cut)? as usize;
        let rec = p.get(off..off + len).ok_or_else(cut)?;
        let link = |at: usize, n: usize| rec.get(at..at + n).ok_or_else(cut);
        match u16_at(rec, 12).ok_or_else(cut)? {
            // a small value in its root: the length at 14, the bytes at 20
            0 => {
                let n = u16_at(rec, 14).ok_or_else(cut)? as usize;
                out.extend_from_slice(link(20, n)?);
            }
            3 => out.extend_from_slice(rec.get(14..).ok_or_else(cut)?),
            // an internal node: room for links, number of links (2 bytes; the 2 after it are the level) and 16-byte links
            2 => {
                let n = (u16_at(rec, 16).ok_or_else(cut)? as usize).min(len.saturating_sub(20) / 16);
                for k in 0..n {
                    let l = link(20 + 16 * k, 16)?;
                    self.lob_node(u16_at(l, 12).unwrap_or(0), u32_at(l, 8).unwrap_or(0), u16_at(l, 14).unwrap_or(0) as usize, depth + 1, out)?;
                }
            }
            // a root: 24 bytes of header (type, room for links, number of links, level) and then 12-byte links like those of a
            // type 4 pointer. The room beyond the number of links holds whatever was there before
            5 => {
                let n = (u16_at(rec, 16).ok_or_else(cut)? as usize).min(len.saturating_sub(24) / 12);
                for k in 0..n {
                    let l = link(24 + 12 * k, 12)?;
                    self.lob_node(u16_at(l, 8).unwrap_or(0), u32_at(l, 4).unwrap_or(0), u16_at(l, 10).unwrap_or(0) as usize, depth + 1, out)?;
                }
            }
            other => return Err(fail(format!("a record of type {} in a large value is not read", other))),
        }
        Ok(())
    }

    /// Whether the 16 or 24 bytes in the row of a `text`, `ntext` or `image` column are a pointer (their file id is that of
    /// a data file) and not a value kept in the row by the `text in row` option.
    fn is_text_pointer(files: &HashSet<u16>, b: &[u8]) -> bool {
        matches!(b.len(), 16 | 24) && u16_at(b, 12).is_some_and(|f| files.contains(&f))
    }

    /// Stream the rows of a table in batches (512 rows at a time) without collecting them all into memory.
    pub fn stream_rows<F>(&mut self, t: &TableMeta, mut on_batch: F) -> Res<HashMap<String, Skip>>
    where
        F: FnMut(Vec<Vec<Value>>) -> Res<()>,
    {
        let mut skipped = HashMap::new();
        let Some((obj, idx, clustered)) = t.data else { return Ok(skipped) };
        let cols: Vec<&ColMeta> = t.cols.iter().filter(|c| !c.computed).collect();
        let plan = Plan::new(t, &cols);
        let files = self.files.clone();
        let mut batch = Vec::with_capacity(512);
        for pid in self.leaf_pages(obj, idx, clustered) {
            let p = self.page(pid)?;
            for off in Self::slots(&p) {
                let Some(r) = Rec::new(&p, off) else { continue };
                if !matches!(r.kind(), 0 | 1) {
                    continue;
                }
                batch.push(plan.decode(&r, &cols, &files, &mut skipped, &mut |ptr| self.lob(ptr)));
                if batch.len() >= 512 {
                    on_batch(std::mem::replace(&mut batch, Vec::with_capacity(512)))?;
                }
            }
        }
        if !batch.is_empty() {
            on_batch(batch)?;
        }
        Ok(skipped)
    }

    /// Decode at most `limit` rows of a table.
    pub fn sample_rows(&mut self, t: &TableMeta, limit: usize) -> Res<Vec<Vec<Value>>> {
        let mut out = Vec::new();
        let Some((obj, idx, clustered)) = t.data else { return Ok(out) };
        let cols: Vec<&ColMeta> = t.cols.iter().filter(|c| !c.computed).collect();
        let plan = Plan::new(t, &cols);
        let files = self.files.clone();
        let mut skipped = HashMap::new();
        for pid in self.leaf_pages(obj, idx, clustered) {
            let p = self.page(pid)?;
            for off in Self::slots(&p) {
                let Some(r) = Rec::new(&p, off) else { continue };
                if !matches!(r.kind(), 0 | 1) {
                    continue;
                }
                out.push(plan.decode(&r, &cols, &files, &mut skipped, &mut |ptr| self.lob(ptr)));
                if out.len() >= limit {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }

    /// Decode the rows of a table (only the stored columns: computed columns are not in the pages).
    pub fn rows(&mut self, t: &TableMeta) -> Res<Rows> {
        let mut out = Rows::default();
        let skipped = self.stream_rows(t, |batch| {
            out.rows.extend(batch);
            Ok(())
        })?;
        out.skipped = skipped;
        Ok(out)
    }
}

/// Reads the large value that a pointer in a row leads to.
type LobReader<'a> = &'a mut dyn FnMut(&[u8]) -> Result<Vec<u8>, Unread>;

/// How the columns of a table are laid out in its records.
struct Plan {
    /// per stored column: where it is, and which bit of the null bitmap says it is NULL
    cols: Vec<(Kind, usize)>,
}

#[derive(Clone, Copy)]
enum Kind {
    /// (position in the fixed part, size)
    Fixed(usize, usize),
    /// (position in the fixed part, bit in that byte)
    Bit(usize, u8),
    /// index among the variable-length columns
    Var(usize),
    /// not found in the catalog
    Unknown,
}

pub fn fixed_size(c: &ColMeta) -> usize {
    match c.xtype {
        48 => 1,
        52 => 2,
        56 | 59 | 58 | 122 => 4,
        127 | 62 | 61 | 60 | 189 => 8,
        36 => 16,
        175 | 239 | 173 => c.length.max(0) as usize,
        40 => 3,
        41 | 42 | 43 => {
            let t = if c.scale <= 2 {
                3
            } else if c.scale <= 4 {
                4
            } else {
                5
            };
            t + match c.xtype {
                41 => 0,
                42 => 3,
                _ => 5,
            }
        }
        106 | 108 => match c.prec {
            0..=9 => 5,
            10..=19 => 9,
            20..=28 => 13,
            _ => 17,
        },
        _ => 0,
    }
}

fn default_for_type(ty: &DataType) -> Value {
    match ty {
        DataType::Bit => Value::Bit(false),
        DataType::TinyInt | DataType::SmallInt | DataType::Int => Value::Int(0),
        DataType::BigInt => Value::BigInt(0),
        DataType::Decimal(_, s) => Value::Dec(Dec::new(0, *s)),
        DataType::Money | DataType::SmallMoney => Value::Dec(Dec::new(0, 4)),
        DataType::Float | DataType::Real => Value::Float(0.0),
        DataType::Char(_) | DataType::VarChar(_) | DataType::NChar(_) | DataType::NVarChar(_) | DataType::Text | DataType::NText | DataType::Xml => Value::Str(String::new()),
        DataType::Binary(_) | DataType::VarBinary(_) | DataType::Image | DataType::Timestamp | DataType::HierarchyId | DataType::Geometry | DataType::Geography => Value::Bin(vec![]),
        DataType::Date => Value::Date(NaiveDate::from_ymd_opt(1900, 1, 1).unwrap()),
        DataType::Time(_) => Value::Time(NaiveTime::from_hms_opt(0, 0, 0).unwrap()),
        DataType::DateTime | DataType::SmallDateTime | DataType::DateTime2(_) => Value::DateTime(NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap(), DtKind::DateTime),
        DataType::DateTimeOffset(_) => Value::Dto(chrono::DateTime::parse_from_rfc3339("1900-01-01T00:00:00Z").unwrap()),
        DataType::Guid => Value::Guid(uuid::Uuid::nil()),
        _ => Value::Str(String::new()),
    }
}

impl Plan {
    fn new(t: &TableMeta, cols: &[&ColMeta]) -> Plan {
        let cols = cols
            .iter()
            .map(|c| match t.locs.get(&c.colid) {
                Some(l) => {
                    let kind = match (l.fixed, l.var, l.bitpos) {
                        (Some(pos), _, Some(bit)) if c.xtype == 104 => Kind::Bit(pos, bit),
                        (Some(pos), _, _) => Kind::Fixed(pos, fixed_size(c)),
                        (_, Some(k), _) => Kind::Var(k),
                        _ => Kind::Unknown,
                    };
                    (kind, l.nullbit)
                }
                None => (Kind::Unknown, 0),
            })
            .collect();
        Plan { cols }
    }

    fn decode(&self, r: &Rec, cols: &[&ColMeta], files: &HashSet<u16>, skipped: &mut HashMap<String, Skip>, lob: LobReader) -> Vec<Value> {
        let mut row = Vec::with_capacity(cols.len());
        for (i, c) in cols.iter().enumerate() {
            let (kind, nullbit) = self.cols[i];
            if !matches!(kind, Kind::Unknown) && r.is_null(nullbit) {
                row.push(Value::Null);
                continue;
            }
            let form = || Unread::new(format!("a value of type {} is in a form that is not read", c.xtype));
            let offsets = || Unread::new("the value is not where the record says");
            let v: Result<Value, Unread> = match kind {
                Kind::Fixed(pos, n) => r.fixed(pos, n).ok_or_else(offsets).and_then(|b| fixed_value(c, b).ok_or_else(form)),
                Kind::Bit(pos, bit) => r.fixed(pos, 1).map(|b| Value::Bit(b[0] >> bit & 1 != 0)).ok_or_else(offsets),
                Kind::Var(k) => match r.var(k) {
                    // text, ntext and image keep a pointer in the row, with or without the complex bit; what it leads to
                    // must be read, as the bytes of the pointer are not the value
                    Some((b, complex)) if complex || (matches!(c.xtype, 34 | 35 | 99) && Backup::<std::io::Empty>::is_text_pointer(files, b)) => {
                        lob(b).and_then(|v| var_value(c, &v).ok_or_else(form))
                    }
                    Some((b, _)) => var_value(c, b).ok_or_else(form),
                    // a trailing variable-length column of zero length is not stored at all
                    None if k >= r.nvar => var_value(c, &[]).ok_or_else(form),
                    None => Err(offsets()),
                },
                Kind::Unknown => Err(Unread::new("the column's place in the record is not in the catalog")),
            };
            match v {
                Ok(v) => row.push(v),
                Err(why) => {
                    skipped.entry(c.name.clone()).or_default().add(why);
                    if c.nullable {
                        row.push(Value::Null);
                    } else {
                        row.push(default_for_type(&c.ty));
                    }
                }
            }
        }
        row
    }
}

fn identity_of(b: &[u8], xtype: u8) -> Option<(i64, i64, i64)> {
    let size = match xtype {
        48 => 1,
        52 => 2,
        56 => 4,
        127 => 8,
        _ => return None,
    };
    if b.len() < 3 * size {
        return None;
    }
    let get = |k: usize| -> i64 {
        let mut v = [0u8; 8];
        v[..size].copy_from_slice(&b[k * size..(k + 1) * size]);
        let mut x = i64::from_le_bytes(v);
        if size < 8 && xtype != 48 && (x >> (size * 8 - 1)) & 1 == 1 {
            x -= 1i64 << (size * 8);
        }
        x
    };
    // stored as: last value used, seed, increment
    Some((get(1), get(2), get(0)))
}

/// The engine's type for a column of the backup.
pub fn col_type(xtype: u8, length: i16, prec: u8, scale: u8, utype: u32) -> DataType {
    let max = length < 0;
    match xtype {
        48 => DataType::TinyInt,
        52 => DataType::SmallInt,
        56 => DataType::Int,
        127 => DataType::BigInt,
        104 => DataType::Bit,
        106 | 108 => DataType::Decimal(prec.max(1), scale),
        60 => DataType::Money,
        122 => DataType::SmallMoney,
        62 => DataType::Float,
        59 => DataType::Real,
        175 => DataType::Char(length as i32),
        167 => DataType::VarChar(if max { crate::types::MAX } else { length as i32 }),
        239 => DataType::NChar(length as i32 / 2),
        231 => DataType::NVarChar(if max { crate::types::MAX } else { length as i32 / 2 }),
        173 => DataType::Binary(length as i32),
        165 => DataType::VarBinary(if max { crate::types::MAX } else { length as i32 }),
        36 => DataType::Guid,
        61 => DataType::DateTime,
        58 => DataType::SmallDateTime,
        40 => DataType::Date,
        41 => DataType::Time(scale),
        42 => DataType::DateTime2(scale),
        43 => DataType::DateTimeOffset(scale),
        189 => DataType::Timestamp,
        241 => DataType::Xml,
        35 => DataType::Text,
        99 => DataType::NText,
        34 => DataType::Image,
        98 => DataType::Variant,
        // the CLR types share a type number; hierarchyid is user type 128, geometry and geography are kept in their binary form
        240 if utype == 128 => DataType::HierarchyId,
        240 if utype == 129 => DataType::Geometry,
        240 if utype == 130 => DataType::Geography,
        _ => DataType::VarBinary(crate::types::MAX),
    }
}

const CP1252: [char; 32] = [
    '\u{20AC}', '\u{81}', '\u{201A}', '\u{192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{2C6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8D}', '\u{17D}', '\u{8F}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}',
    '\u{2014}', '\u{2DC}', '\u{2122}', '\u{161}', '\u{203A}', '\u{153}', '\u{9D}', '\u{17E}', '\u{178}',
];

fn cp1252(b: &[u8]) -> String {
    b.iter().map(|&c| if (0x80..0xA0).contains(&c) { CP1252[(c - 0x80) as usize] } else { c as char }).collect()
}

/// The text of a view, procedure, constraint and so on: 8-bit characters, or UTF-16 for a text that needs it. SQL text holds
/// no NUL characters, so zero bytes mean UTF-16.
fn sql_text(b: &[u8]) -> String {
    if b.len().is_multiple_of(2) && b.contains(&0) {
        let s = utf16(b);
        s.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(s)
    } else {
        cp1252(b)
    }
}

fn time_of(b: &[u8], scale: u8) -> Option<NaiveTime> {
    let mut v = [0u8; 8];
    v[..b.len()].copy_from_slice(b);
    let units = u64::from_le_bytes(v);
    let nanos = units.checked_mul(10u64.pow(9 - scale.min(7) as u32))?;
    NaiveTime::from_num_seconds_from_midnight_opt((nanos / 1_000_000_000) as u32, (nanos % 1_000_000_000) as u32)
}

fn date_of(b: &[u8]) -> Option<NaiveDate> {
    let days = u32::from_le_bytes([b[0], b[1], b[2], 0]) as i32;
    NaiveDate::from_num_days_from_ce_opt(days + 1)
}

fn fixed_value(c: &ColMeta, b: &[u8]) -> Option<Value> {
    Some(match c.xtype {
        48 => Value::Int(b[0] as i32),
        52 => Value::Int(i16::from_le_bytes([b[0], b[1]]) as i32),
        56 => Value::Int(i32::from_le_bytes(b.try_into().ok()?)),
        127 => Value::BigInt(i64::from_le_bytes(b.try_into().ok()?)),
        59 => Value::Float(f32::from_le_bytes(b.try_into().ok()?) as f64),
        62 => Value::Float(f64::from_le_bytes(b.try_into().ok()?)),
        60 => Value::Dec(Dec::new(i64::from_le_bytes(b.try_into().ok()?) as i128, 4)),
        122 => Value::Dec(Dec::new(i32::from_le_bytes(b.try_into().ok()?) as i128, 4)),
        36 => Value::Guid(uuid::Uuid::from_bytes_le(b.try_into().ok()?)),
        61 => {
            let ticks = u32::from_le_bytes(b[..4].try_into().ok()?) as i64;
            let days = i32::from_le_bytes(b[4..].try_into().ok()?) as i64;
            let ms = (ticks * 10 + 1) / 3;
            let d = NaiveDate::from_ymd_opt(1900, 1, 1)?.and_hms_opt(0, 0, 0)?;
            Value::DateTime(d.checked_add_signed(Duration::days(days))?.checked_add_signed(Duration::milliseconds(ms))?, DtKind::DateTime)
        }
        58 => {
            let mins = u16::from_le_bytes([b[0], b[1]]) as i64;
            let days = u16::from_le_bytes([b[2], b[3]]) as i64;
            let d = NaiveDate::from_ymd_opt(1900, 1, 1)?.and_hms_opt(0, 0, 0)?;
            Value::DateTime(d.checked_add_signed(Duration::days(days))?.checked_add_signed(Duration::minutes(mins))?, DtKind::SmallDateTime)
        }
        239 => Value::Str(utf16(b)),
        175 => Value::Str(cp1252(b)),
        173 | 189 => Value::Bin(b.to_vec()),
        40 => Value::Date(date_of(b)?),
        41 => Value::Time(time_of(b, c.scale)?),
        42 => {
            let n = b.len() - 3;
            Value::DateTime(NaiveDateTime::new(date_of(&b[n..])?, time_of(&b[..n], c.scale)?), DtKind::DateTime2)
        }
        43 => {
            use chrono::TimeZone;
            let n = b.len() - 5;
            let utc = NaiveDateTime::new(date_of(&b[n..n + 3])?, time_of(&b[..n], c.scale)?);
            let off = i16::from_le_bytes([b[n + 3], b[n + 4]]) as i32;
            Value::Dto(chrono::FixedOffset::east_opt(off * 60)?.from_utc_datetime(&utc))
        }
        106 | 108 => {
            let mut m = [0u8; 16];
            m[..b.len() - 1].copy_from_slice(&b[1..]);
            let v = u128::from_le_bytes(m) as i128;
            Value::Dec(Dec::new(if b[0] == 1 { v } else { -v }, c.scale))
        }
        _ => return None,
    })
}

fn var_value(c: &ColMeta, b: &[u8]) -> Option<Value> {
    match c.xtype {
        231 => Some(Value::Str(utf16(b))),
        167 => Some(Value::Str(cp1252(b))),
        165 | 240 => Some(Value::Bin(b.to_vec())),
        241 => crate::binxml::to_xml(b).ok().map(Value::Str),
        35 => Some(Value::Str(cp1252(b))),
        99 => Some(Value::Str(utf16(b))),
        34 => Some(Value::Bin(b.to_vec())),
        98 => variant_value(c, b),
        _ => None,
    }
}

/// A `sql_variant`: the base type, a byte that is 1, the properties of the type, and the value in the form of that type.
/// Seen in the system tables of the sample: `tinyint`, `int`, `bigint`, `bit` (no properties), `nvarchar` (maximum length in
/// bytes as 2 bytes, then the collation id as 4 bytes) and `varbinary` (maximum length). The other types without
/// properties, and `char`, `varchar`, `nchar` and `binary`, follow the same form; `decimal`, `time`, `datetime2` and
/// `datetimeoffset` carry properties whose layout has not been seen, so they are not decoded.
fn variant_value(c: &ColMeta, b: &[u8]) -> Option<Value> {
    let (&base, rest) = b.split_first()?;
    let rest = match rest.split_first()? {
        (1, r) => r,
        _ => return None,
    };
    let mut t = c.clone();
    t.xtype = base;
    match base {
        104 => Some(Value::Bit(*rest.first()? != 0)),
        48 | 52 | 56 | 127 | 59 | 62 | 60 | 122 | 36 | 61 | 58 | 40 => (rest.len() == fixed_size(&t)).then(|| fixed_value(&t, rest)).flatten(),
        231 | 239 => Some(Value::Str(utf16(rest.get(6..)?))),
        167 | 175 => Some(Value::Str(cp1252(rest.get(6..)?))),
        165 | 173 => Some(Value::Bin(rest.get(2..)?.to_vec())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 16-byte pointers of the system tables of the sample backup (object 145 holds the XML schema components) lead to
    /// roots in text pages, which lead to the data: the same form that `text`, `ntext` and `image` columns use.
    #[test]
    fn text_pointers_of_the_system_tables_are_followed() {
        let Ok(f) = std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/resources/AdventureWorks2025.bak")) else { return };
        let mut b = Backup::open(Expanded::open(std::io::BufReader::new(f)).unwrap().unwrap()).unwrap();
        let keys: Vec<(u32, u16)> = b.by_obj.keys().copied().filter(|k| k.0 == 145).collect();
        let mut pointers: Vec<Vec<u8>> = vec![];
        for (obj, idx) in keys {
            for pid in b.leaf_pages(obj, idx, false) {
                let p = b.page(pid).unwrap();
                for off in Backup::<std::io::BufReader<std::fs::File>>::slots(&p) {
                    let Some(r) = Rec::new(&p, off) else { continue };
                    for i in 0..r.nvar {
                        if let Some((v, true)) = r.var(i) {
                            if v.len() == 16 {
                                pointers.push(v.to_vec());
                            }
                        }
                    }
                }
            }
        }
        assert!(pointers.len() >= 100, "{}", pointers.len());
        let mut sized = 0;
        for ptr in &pointers {
            let v = b.lob(ptr).unwrap_or_else(|e| panic!("{} {}", e.cause, e.example));
            assert!(!v.is_empty());
            sized += v.len();
        }
        assert!(sized > 100_000, "{}", sized);
    }

    type Mem = Backup<std::io::Cursor<Vec<u8>>>;

    /// A page of a file: its type and its records.
    fn page_of(typ: u8, records: &[Vec<u8>]) -> Vec<u8> {
        let mut p = vec![0u8; PAGE];
        p[0] = 1;
        p[1] = typ;
        p[22..24].copy_from_slice(&(records.len() as u16).to_le_bytes());
        let mut at = 96;
        for (i, r) in records.iter().enumerate() {
            p[at..at + r.len()].copy_from_slice(r);
            p[PAGE - 2 * (i + 1)..PAGE - 2 * i].copy_from_slice(&(at as u16).to_le_bytes());
            at += r.len() + r.len() % 2;
        }
        p
    }

    /// A backup that holds just these pages: ((file, page), bytes).
    fn memory(pages: Vec<((u16, u32), Vec<u8>)>) -> Mem {
        // a stream that starts like an uncompressed backup is read as it is
        let mut bytes = b"TAPE".to_vec();
        let mut loc = HashMap::new();
        for (id, p) in pages {
            loc.insert(id, bytes.len() as u64);
            bytes.extend(p);
        }
        let files = loc.keys().map(|k: &(u16, u32)| k.0).collect();
        let ex = Expanded::open(std::io::Cursor::new(bytes)).unwrap().unwrap();
        Backup { ex, loc, by_obj: HashMap::new(), links: HashMap::new(), files, db_name: String::new(), schemas: HashMap::new() }
    }

    /// A record of a text page: its type and what follows it.
    fn text_record(kind: u16, body: &[u8]) -> Vec<u8> {
        let mut r = vec![0u8; 14];
        r[2..4].copy_from_slice(&((14 + body.len()) as u16).to_le_bytes());
        r[12..14].copy_from_slice(&kind.to_le_bytes());
        r.extend_from_slice(body);
        r
    }

    fn small_root(data: &[u8]) -> Vec<u8> {
        let mut body = (data.len() as u16).to_le_bytes().to_vec();
        body.extend_from_slice(&[0; 4]);
        body.extend_from_slice(data);
        text_record(0, &body)
    }

    fn pointer16(file: u16, page: u32, slot: u16) -> Vec<u8> {
        let mut b = vec![0, 0, 0xD1, 7, 0, 0, 0, 0];
        b.extend_from_slice(&page.to_le_bytes());
        b.extend_from_slice(&file.to_le_bytes());
        b.extend_from_slice(&slot.to_le_bytes());
        b
    }

    /// A pointer with a 12-byte header and 12-byte links to (file, page, slot).
    fn pointer_with_links(kind: u8, level: u8, links: &[(u16, u32, u16)]) -> Vec<u8> {
        let mut b = vec![0u8; 12];
        b[0] = kind;
        b[1] = level;
        for (file, page, slot) in links {
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&page.to_le_bytes());
            b.extend_from_slice(&file.to_le_bytes());
            b.extend_from_slice(&slot.to_le_bytes());
        }
        b
    }

    /// The forms of large values: row overflow (type 2), a large value (type 4, at any level), a small value in its root, and
    /// a page in a second data file. The sample backup has no user column of these forms, so they are built here.
    #[test]
    fn large_values_are_followed_in_each_form() {
        let mut b = memory(vec![
            ((1, 20), page_of(3, &[text_record(3, b"first "), small_root(b"small"), text_record(9, b"?")])),
            ((3, 7), page_of(3, &[text_record(3, b"second"), small_root(b"other file")])),
        ]);
        assert_eq!(b.lob(&pointer_with_links(2, 0, &[(1, 20, 0)])).unwrap(), b"first ");
        assert_eq!(b.lob(&pointer_with_links(4, 1, &[(1, 20, 0), (3, 7, 0)])).unwrap(), b"first second");
        assert_eq!(b.lob(&pointer16(1, 20, 1)).unwrap(), b"small");
        assert_eq!(b.lob(&pointer16(3, 7, 1)).unwrap(), b"other file");
        // what cannot be read says why, and where
        let e = b.lob(&pointer16(1, 20, 2)).unwrap_err();
        assert_eq!(e.cause, "a record of type 9 in a large value is not read");
        assert!(e.example.starts_with("16-byte pointer 0x0000D1") && e.example.ends_with("page 1:20 slot 2"), "{}", e.example);
        assert_eq!(b.lob(&pointer16(1, 99, 0)).unwrap_err().cause, "a page of a large value is not in the backup");
        assert_eq!(b.lob(&pointer_with_links(8, 0, &[(1, 20, 0)])).unwrap_err().cause, "a pointer of type 8 and 24 bytes is not read");
    }

    /// The root and internal nodes of a large value hold the number of their links and, after it, their level in the tree;
    /// the room for further links is not cleared.
    #[test]
    fn only_the_links_in_use_are_followed_whatever_the_level() {
        let head = |room: u16, used: u16, level: u16| [room, used, level].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
        let link = |page: u32| [&page.to_le_bytes()[..], &1u16.to_le_bytes(), &0u16.to_le_bytes()].concat();
        // a root of level 1 with one link in use and a leftover one
        let mut root = head(5, 1, 1);
        root.extend_from_slice(&[0; 4]);
        for page in [31u32, 99] {
            root.extend_from_slice(&[0; 4]); // size
            root.extend(link(page));
        }
        // an internal node of level 1 with two links in use and a leftover one
        let mut node = head(501, 2, 1);
        for page in [32u32, 33, 99] {
            node.extend_from_slice(&[0; 8]); // offset
            node.extend(link(page));
        }
        let mut b = memory(vec![
            ((1, 30), page_of(3, &[text_record(5, &root)])),
            ((1, 31), page_of(4, &[text_record(2, &node)])),
            ((1, 32), page_of(3, &[text_record(3, b"one ")])),
            ((1, 33), page_of(3, &[text_record(3, b"two")])),
        ]);
        assert_eq!(b.lob(&pointer16(1, 30, 0)).unwrap(), b"one two");
    }

    /// A row with one variable-length column.
    fn row_with(value: &[u8], complex: bool) -> Vec<u8> {
        // status (null bitmap, variable columns), unused, end of the fixed part, column count, null bits, variable count, end
        let mut r = vec![0x30, 0, 4, 0, 1, 0, 0, 1, 0];
        let end = (r.len() + 2 + value.len()) as u16 | if complex { 0x8000 } else { 0 };
        r.extend_from_slice(&end.to_le_bytes());
        r.extend_from_slice(value);
        r
    }

    /// A `text` column whose pointer cannot be followed is NULL and counted with the cause, never the bytes of the pointer; a
    /// value kept in the row is the value.
    #[test]
    fn a_pointer_that_cannot_be_followed_is_not_taken_for_the_value() {
        let col = ColMeta { colid: 1, name: "notes".into(), xtype: 35, utype: 0, length: 16, prec: 0, scale: 0, status: 0, ty: DataType::Text, nullable: true, identity: None, computed: false, definition: None, persisted: false };
        let plan = Plan { cols: vec![(Kind::Var(0), 0)] };
        let mut b = memory(vec![((1, 20), page_of(3, &[small_root(b"short note")]))]);
        let files = b.files.clone();
        let mut skipped = HashMap::new();
        let mut decode = |value: &[u8], complex: bool, skipped: &mut HashMap<String, Skip>| {
            let row = row_with(value, complex);
            plan.decode(&Rec::new(&row, 0).unwrap(), &[&col], &files, skipped, &mut |ptr| b.lob(ptr)).remove(0)
        };
        for complex in [false, true] {
            assert_eq!(decode(&pointer16(1, 20, 0), complex, &mut skipped).to_string(), "short note");
        }
        for text in ["sixteen letters!", "twenty-four characters!!", "other"] {
            assert_eq!(decode(text.as_bytes(), false, &mut skipped).to_string(), text);
        }
        assert!(skipped.is_empty(), "{:?}", skipped);
        for complex in [false, true] {
            assert!(decode(&pointer16(1, 99, 0), complex, &mut skipped).is_null());
        }
        let s = &skipped["notes"];
        assert_eq!(s.count, 2);
        assert!(s.describe().starts_with("2 x a page of a large value is not in the backup [for example 16-byte pointer 0x"), "{}", s.describe());
    }

    /// Pages that the PFS page of their file marks as free hold rows of before, and are not read.
    #[test]
    fn pages_that_are_not_allocated_are_left_out() {
        let mut pfs = page_of(PFS_PAGE, &[]);
        pfs[PFS_BYTES + 20] = PFS_ALLOCATED | 4;
        pfs[PFS_BYTES + 21] = 4;
        let mut b = memory(vec![((1, 1), pfs), ((1, 20), page_of(1, &[])), ((1, 21), page_of(1, &[])), ((1, PFS_SPAN + 5), page_of(1, &[]))]);
        // the last page is in an interval whose PFS page is not in the backup: it stays
        b.by_obj.insert((5, 0), vec![20, 21, PFS_SPAN + 5]);
        b.drop_free_pages().unwrap();
        assert_eq!(b.by_obj[&(5, 0)], vec![20, PFS_SPAN + 5]);
    }

    /// The text of a module is 8-bit, or UTF-16 when it has characters that need it.
    #[test]
    fn module_text_in_utf16_is_recognised() {
        let text = "CREATE VIEW v AS SELECT N'\u{4e2d}' AS c";
        let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(sql_text(&wide), text);
        assert_eq!(sql_text(&[&[0xFF, 0xFE][..], &wide].concat()), text);
        assert_eq!(sql_text(b"SELECT 'caf\xe9 \x80'"), "SELECT 'caf\u{e9} \u{20ac}'");
    }

    fn variants(b: &mut Backup<std::io::BufReader<std::fs::File>>, obj: u32, col: usize) -> Vec<Vec<u8>> {
        let mut out = vec![];
        for pid in b.leaf_pages(obj, 1, true) {
            let p = b.page(pid).unwrap();
            for off in Backup::<std::io::BufReader<std::fs::File>>::slots(&p) {
                let Some(r) = Rec::new(&p, off) else { continue };
                if r.kind() == 0 {
                    if let Some((v, false)) = r.var(col) {
                        out.push(v.to_vec());
                    }
                }
            }
        }
        out
    }

    /// `sql_variant` values of the system tables: the extended properties of the sample (`sysxprops`, nvarchar descriptions)
    /// and the numbers of `sysobjvalues`.
    #[test]
    fn sql_variant_values_of_the_system_tables_are_decoded() {
        let Ok(f) = std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/resources/AdventureWorks2025.bak")) else { return };
        let mut b = Backup::open(Expanded::open(std::io::BufReader::new(f)).unwrap().unwrap()).unwrap();
        let col = ColMeta { colid: 1, name: "value".into(), xtype: 98, utype: 0, length: 8016, prec: 0, scale: 0, status: 0, ty: DataType::Variant, nullable: true, identity: None, computed: false, definition: None, persisted: false };
        let texts: Vec<String> = variants(&mut b, SYSXPROPS, 1).iter().filter_map(|v| variant_value(&col, v)).map(|v| v.to_string()).collect();
        assert_eq!(texts.len(), 538, "every description decodes");
        assert!(texts.iter().all(|t| !t.is_empty() && !t.contains('\u{0}')));
        assert!(texts.iter().any(|t| t.starts_with("Primary key for ")), "{:?}", &texts[..3]);
        // sysobjvalues: tinyint, int, bigint, bit, nvarchar and varbinary values, all of them in the forms that are decoded
        let all = variants(&mut b, SYSOBJVALUES, 0);
        let decoded: Vec<Value> = all.iter().filter_map(|v| variant_value(&col, v)).collect();
        assert_eq!(decoded.len(), all.iter().filter(|v| !v.is_empty()).count());
        assert!(decoded.iter().any(|v| matches!(v, Value::BigInt(_))) && decoded.iter().any(|v| matches!(v, Value::Int(2))) && decoded.iter().any(|v| matches!(v, Value::Bit(true))));
        assert!(decoded.iter().any(|v| matches!(v, Value::Bin(x) if x.len() == 8)), "a varbinary");
        assert!(decoded.iter().any(|v| matches!(v, Value::Str(x) if x.starts_with("microsoft.sqlserver"))));
        // forms that have not been seen are left alone
        assert!(variant_value(&col, &[0x6C, 1, 10, 2, 1, 0, 0, 0, 0]).is_none(), "decimal");
        assert!(variant_value(&col, &[0x38, 2, 1, 0, 0, 0]).is_none(), "an unknown version");
    }
}
