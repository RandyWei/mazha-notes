-- 码札云空间 C5 历史与回收站清理索引：只增不删，建表/建索引均幂等。
-- 复用 001 已存在的 trash 表，不改动旧列、不删除任何历史数据；
-- 快照载荷是 MZR1 + 合并正文 UTF-8 字节，size_bytes 记录载荷长度供摘要与配额读取。

CREATE TABLE IF NOT EXISTS revisions (
    revision_id TEXT PRIMARY KEY,
    doc_uuid    TEXT NOT NULL REFERENCES documents(doc_uuid) ON DELETE CASCADE,
    author      TEXT NOT NULL,
    created_at  BIGINT NOT NULL,
    summary     TEXT NOT NULL,
    snapshot    BYTEA NOT NULL,
    size_bytes  BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_revisions_doc ON revisions(doc_uuid, created_at DESC);

-- 回收站按 purge_after 惰性清扫，索引避免每次列举都全表扫描。
CREATE INDEX IF NOT EXISTS idx_trash_purge_after ON trash(purge_after);

INSERT INTO schema_migrations (version, applied_at) VALUES (4, 0)
    ON CONFLICT (version) DO NOTHING;
