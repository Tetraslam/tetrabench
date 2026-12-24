use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::{collections::HashSet, path::Path};

pub(crate) fn open(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch(
        "PRAGMA query_only=ON; PRAGMA busy_timeout=2000; PRAGMA temp_store=MEMORY;",
    )?;
    Ok(conn)
}

// Only constant identifiers from these two layouts are interpolated into SQL.
pub(crate) struct Schema {
    pub sessions: &'static str,
    pub messages: &'static str,
    pub parts: &'static str,
    pub indexed_parts: bool,
    columns: [HashSet<String>; 3],
}

impl Schema {
    pub fn has(&self, table: &str, column: &str) -> bool {
        [self.sessions, self.messages, self.parts]
            .iter()
            .position(|&t| t == table)
            .is_some_and(|i| self.columns[i].contains(column))
    }
}

pub(crate) fn schemas(conn: &Connection) -> Result<Vec<Schema>> {
    let mut result = Vec::new();
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?)")?;
    for (sessions, messages, parts) in [
        ("session_v2", "session_message", "session_part"),
        ("session", "message", "part"),
    ] {
        let mut columns: [HashSet<String>; 3] = Default::default();
        for (slot, table) in columns.iter_mut().zip([sessions, messages, parts]) {
            *slot = stmt
                .query_map([table], |r| r.get(0))?
                .collect::<rusqlite::Result<HashSet<String>>>()?;
        }
        let schema = Schema {
            sessions,
            messages,
            parts,
            indexed_parts: conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?) i
                 JOIN pragma_index_info(i.name) k ON k.seqno=0
                 WHERE i.partial=0 AND k.name='session_id')",
                [parts],
                |r| r.get(0),
            )?,
            columns,
        };
        if schema.has(sessions, "id") {
            result.push(schema);
        }
    }
    Ok(result)
}
