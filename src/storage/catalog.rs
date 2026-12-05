//! System catalog: table/column/index definitions (pg_class, pg_attribute, pg_index).

use super::codec::{Dec, Enc};
use crate::error::Result;
use crate::types::DataType;

pub type Oid = u32;

/// First OID handed out to user objects (FirstNormalObjectId in PostgreSQL).
pub const FIRST_NORMAL_OID: Oid = 16384;

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    /// Default expression as SQL text (pg_attrdef.adbin, deparsed).
    pub default: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexDef {
    pub oid: Oid,
    pub name: String,
    pub columns: Vec<usize>,
    pub unique: bool,
    pub primary: bool,
    /// true for indexes created implicitly by UNIQUE / PRIMARY KEY constraints
    pub constraint: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableDef {
    pub oid: Oid,
    pub name: String,
    pub columns: Vec<Column>,
    pub indexes: Vec<IndexDef>,
}

impl TableDef {
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    pub fn encode(&self, e: &mut Enc) {
        e.u32(self.oid);
        e.str(&self.name);
        e.u16(self.columns.len() as u16);
        for c in &self.columns {
            e.str(&c.name);
            e.datatype(c.ty);
            e.u8(c.not_null as u8);
            e.opt_str(c.default.as_deref());
        }
        e.u16(self.indexes.len() as u16);
        for i in &self.indexes {
            e.u32(i.oid);
            e.str(&i.name);
            e.u16(i.columns.len() as u16);
            for c in &i.columns {
                e.u16(*c as u16);
            }
            e.u8(i.unique as u8 | (i.primary as u8) << 1 | (i.constraint as u8) << 2);
        }
    }

    pub fn decode(d: &mut Dec) -> Result<TableDef> {
        let oid = d.u32()?;
        let name = d.str()?;
        let ncols = d.u16()?;
        let mut columns = Vec::new();
        for _ in 0..ncols {
            columns.push(Column {
                name: d.str()?,
                ty: d.datatype()?,
                not_null: d.u8()? != 0,
                default: d.opt_str()?,
            });
        }
        let nidx = d.u16()?;
        let mut indexes = Vec::new();
        for _ in 0..nidx {
            let oid = d.u32()?;
            let name = d.str()?;
            let n = d.u16()?;
            let mut cols = Vec::new();
            for _ in 0..n {
                cols.push(d.u16()? as usize);
            }
            let flags = d.u8()?;
            indexes.push(IndexDef {
                oid,
                name,
                columns: cols,
                unique: flags & 1 != 0,
                primary: flags & 2 != 0,
                constraint: flags & 4 != 0,
            });
        }
        Ok(TableDef {
            oid,
            name,
            columns,
            indexes,
        })
    }
}
