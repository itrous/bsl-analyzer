//! File-scoped probes for incremental graph updates. The read-side casing
//! check includes all node kinds. Only body-derived sources are removed.
use rusqlite::Connection;
use std::collections::HashSet;

pub(super) const INDEX: &str = "CREATE INDEX node_files ON nodes(file_root_id, file_path, kind) WHERE file_root_id IS NOT NULL AND file_path IS NOT NULL";

// A schema-44 database or a private retry may lack the optional index.
// Only force keys-first for the exact index built by this writer.
fn sources(db: &Connection) -> rusqlite::Result<&'static str> {
    let indexed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='index' AND name='node_files' AND tbl_name='nodes' AND sql=?1)",
        [INDEX], |row| row.get(0))?;
    Ok(if indexed {
        "changed_file_keys k CROSS JOIN nodes n INDEXED BY node_files"
    } else {
        "nodes n CROSS JOIN changed_file_keys k"
    })
}

const MATCH_FILE: &str = "n.file_root_id=k.root_id AND n.file_path=k.path";

pub(super) fn old_refs(db: &Connection) -> rusqlite::Result<HashSet<String>> {
    let sql = format!(
        "SELECT DISTINCT e.to_id FROM {} CROSS JOIN edges e
        WHERE {MATCH_FILE} AND e.from_id=n.id
        AND (e.to_id LIKE 'mdo/%' OR e.to_id LIKE 'attribute/%')",
        sources(db)?
    );
    db.prepare(&sql)?.query_map([], |row| row.get(0))?.collect()
}

// Recompute the IDs on this connection for every transaction, including
// retries on a backup. The write set includes deleted and XML paths.
pub(super) fn remove(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "DROP TABLE IF EXISTS temp.old_bsl_ids;
        CREATE TEMP TABLE old_bsl_ids(id TEXT PRIMARY KEY) WITHOUT ROWID;",
    )?;
    let sql = format!(
        "INSERT OR IGNORE INTO old_bsl_ids SELECT n.id FROM {}
        WHERE {MATCH_FILE} AND n.kind IN ('method','module')",
        sources(db)?
    );
    db.execute(&sql, [])?;
    db.execute(
        "INSERT OR IGNORE INTO affected_degree(id)
        SELECT DISTINCT to_id FROM edges WHERE from_id IN (SELECT id FROM old_bsl_ids)",
        [],
    )?;
    db.execute("DELETE FROM edges WHERE from_id IN (SELECT id FROM old_bsl_ids)", [])?;
    db.execute("DELETE FROM nodes WHERE id IN (SELECT id FROM old_bsl_ids)", [])?;
    db.execute_batch("DROP TABLE temp.old_bsl_ids")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE nodes(id TEXT PRIMARY KEY,kind TEXT,file_root_id TEXT,file_path TEXT) WITHOUT ROWID;
            CREATE TABLE edges(from_id TEXT,to_id TEXT,kind TEXT,site INTEGER);
            CREATE INDEX edges_from ON edges(from_id,kind);
            CREATE INDEX nodes_kind ON nodes(kind);
            CREATE TEMP TABLE changed_file_keys(root_id TEXT,path TEXT,PRIMARY KEY(root_id,path)) WITHOUT ROWID;
            CREATE TEMP TABLE affected_degree(id TEXT PRIMARY KEY) WITHOUT ROWID;
            INSERT INTO affected_degree VALUES('prior');
            INSERT INTO nodes VALUES ('meta','mdo','a','X'),('no','method',NULL,NULL),
                ('m','method','a','X'),('body','module','a','X'),('other','method','b','X'),
                ('case','method','a','x'),('empty','module','a','Y');
            INSERT INTO edges VALUES ('meta','attribute/Ё','contains',1),('m','mdo/A','call',2),
                ('body','mdo/b','call',3),('m','m','call',4),('other','m','call',5),
                ('case','mdo/C','call',6),('no','mdo/D','call',7),('m','mdo/A','call',8);
            INSERT INTO edges SELECT * FROM edges;
            WITH RECURSIVE nums(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM nums WHERE i<128)
            INSERT INTO nodes SELECT 'n'||i,CASE i%3 WHEN 0 THEN 'method' WHEN 1 THEN 'module' ELSE 'attribute' END,
              CASE i%2 WHEN 0 THEN 'a' ELSE 'b' END, 'p'||(i%5) FROM nums;
            INSERT INTO edges SELECT a.id,'mdo/'||b.id,'ref',1 FROM nodes a,nodes b WHERE b.id IN ('m','no','other');").unwrap();
        db
    }

    fn dump(db: &Connection) -> Vec<String> {
        db.prepare(
            "SELECT 'n'||id FROM nodes UNION ALL SELECT 'e'||rowid FROM edges
          UNION ALL SELECT 'd'||id FROM affected_degree ORDER BY 1",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    #[test]
    fn both_plans_match_original_queries_and_preserve_non_body_sources() {
        let db = fixture();
        for ddl in ["", "CREATE INDEX node_files ON nodes(kind)", INDEX] {
            db.execute_batch("DROP INDEX IF EXISTS node_files").unwrap();
            db.execute_batch(ddl).unwrap();
            assert_eq!(sources(&db).unwrap().contains("INDEXED BY"), ddl == INDEX);
            for keys in [
                "",
                "('a','X')",
                "('b','X'),('a','x')",
                "('a','p0'),('b','p1'),('a','Y'),('a','missing')",
            ] {
                db.execute_batch("DELETE FROM changed_file_keys").unwrap();
                if !keys.is_empty() {
                    db.execute_batch(&format!("INSERT INTO changed_file_keys VALUES {keys}"))
                        .unwrap();
                }
                let expected: HashSet<String> = db
                    .prepare(
                        "SELECT DISTINCT e.to_id FROM edges e JOIN nodes n ON e.from_id=n.id
                   JOIN changed_file_keys k ON k.root_id=n.file_root_id AND k.path=n.file_path
                   WHERE e.to_id LIKE 'mdo/%' OR e.to_id LIKE 'attribute/%'",
                    )
                    .unwrap()
                    .query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                assert_eq!(old_refs(&db).unwrap(), expected);
                let ids = "SELECT n.id FROM nodes n JOIN changed_file_keys k ON k.root_id=n.file_root_id AND k.path=n.file_path WHERE n.kind IN ('method','module')";
                db.execute_batch(&format!("BEGIN;
                  INSERT OR IGNORE INTO affected_degree SELECT DISTINCT to_id FROM edges WHERE from_id IN ({ids});
                  DELETE FROM edges WHERE from_id IN ({ids});
                  DELETE FROM nodes WHERE id IN ({ids});")).unwrap();
                let reference = dump(&db);
                db.execute_batch("ROLLBACK; BEGIN").unwrap();
                remove(&db).unwrap();
                assert_eq!(dump(&db), reference);
                db.execute_batch("ROLLBACK").unwrap();
            }
        }
    }

    #[test]
    fn failed_delete_does_not_leak_ids_into_retry() {
        let db = fixture();
        let initial = dump(&db);
        db.execute_batch("INSERT INTO changed_file_keys VALUES ('a','X');
          BEGIN; CREATE TEMP TRIGGER fail BEFORE DELETE ON nodes BEGIN SELECT RAISE(ABORT,'stop'); END;").unwrap();
        assert!(remove(&db).is_err());
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(dump(&db), initial);
        db.execute_batch("BEGIN; UPDATE changed_file_keys SET root_id='b';").unwrap();
        remove(&db).unwrap();
        db.execute_batch("COMMIT").unwrap();
        let after = dump(&db);
        assert!(after.contains(&"nm".to_owned()));
        assert!(!after.contains(&"nother".to_owned()));
    }
}
