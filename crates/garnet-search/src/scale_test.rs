//! Repeatable query benchmark; excludes repository ingestion and cold disk I/O.
use super::*;
#[test]
#[ignore = "manual 100k-file warm-query benchmark"]
fn selective_literal_100k_files() {
    let dir = tempfile::tempdir().unwrap();
    let index = Index::new(dir.path());
    let db = index.connect().unwrap();
    db.execute_batch("BEGIN;
        INSERT INTO commits VALUES(printf('%064d',0),'zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz','root','A',0,0,'test');
        INSERT INTO selections(id,key,closure,level) VALUES(1,'tip',0,2);
        INSERT INTO selected VALUES(1,printf('%064d',0));
        WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<99999)
        INSERT INTO blobs(id,text) SELECT printf('blob%06d',i),printf('fn function_%06d() {}',i) FROM n;
        INSERT INTO content_fts(rowid,text) SELECT rowid,text FROM blobs;
        INSERT INTO entries SELECT printf('dir%d',(rowid-1)/100),id||'.rs',id,0 FROM blobs;
        INSERT INTO entries SELECT DISTINCT 'root',dir,dir,1 FROM entries;
        COMMIT;").unwrap();
    let mut samples = Vec::new();
    for i in 0..31 {
        let before = std::time::Instant::now();
        let result = query::search(
            &db,
            1,
            false,
            &SearchQuery {
                text: format!("function_{:06}", i * 3219),
                search_commits: false,
                ..Default::default()
            },
        );
        let (hits, more) = result.unwrap();
        assert_eq!(hits.len(), 1);
        assert!(!more);
        if i > 0 {
            samples.push(before.elapsed())
        }
    }
    samples.sort();
    eprintln!(
        "100k paths / 100k distinct blobs, 30 warm selective searches: median {:?}, p95 {:?}",
        samples[15], samples[28]
    );
}
