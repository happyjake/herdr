`jobs.db` and `jobs.db-wal` are a real pair, made once with SQLite 3.55: WAL
mode, one row, `PRAGMA wal_checkpoint(TRUNCATE)`, automatic checkpoints off, a
second row, then both files copied while the connection was still open. SQLite
reads two rows from the pair. The second row is only in the log, so the file
alone holds one.
