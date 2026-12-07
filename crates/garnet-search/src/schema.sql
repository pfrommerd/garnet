PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS commits(id TEXT PRIMARY KEY, change_id TEXT NOT NULL, tree TEXT NOT NULL, author TEXT NOT NULL, time INTEGER NOT NULL, committed INTEGER NOT NULL, description TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS parents(child TEXT, parent TEXT, PRIMARY KEY(child,parent)) WITHOUT ROWID;
-- A commit all of whose ancestors are indexed as well.
CREATE TABLE IF NOT EXISTS coverage(id TEXT PRIMARY KEY, files INTEGER NOT NULL, metadata INTEGER NOT NULL);
-- The commits a resolved revset selects. With closure, `selected` holds heads and stands for their ancestors too.
-- level: 0 while the selected commits are being indexed, 1 once their metadata is, 2 once their files are.
CREATE TABLE IF NOT EXISTS selections(id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT NOT NULL UNIQUE, closure INTEGER NOT NULL, level INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS selected(sel INTEGER, id TEXT, PRIMARY KEY(sel,id)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS dirs(id TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS entries(dir TEXT, name TEXT, child TEXT NOT NULL, folder INTEGER NOT NULL, PRIMARY KEY(dir,name)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS by_directory ON entries(dir,child) WHERE folder=1;
CREATE INDEX IF NOT EXISTS by_child ON entries(folder,child);
CREATE TABLE IF NOT EXISTS blobs(rowid INTEGER PRIMARY KEY, id TEXT UNIQUE, text TEXT);
CREATE VIRTUAL TABLE IF NOT EXISTS content_fts USING fts5(text,content='blobs',content_rowid='rowid',tokenize='trigram case_sensitive 1');
CREATE VIRTUAL TABLE IF NOT EXISTS message_fts USING fts5(description,content='commits',content_rowid='rowid',tokenize='trigram case_sensitive 1');
