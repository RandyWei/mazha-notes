-- C3 附件元数据：字节由 AssetStore（文件系统 / 内存）按哈希存放，这里只管归属与引用计数。
-- 空间删除时外键级联清理索引，避免留下无主附件记录。

CREATE TABLE IF NOT EXISTS assets (
    asset_hash TEXT PRIMARY KEY,
    space_id   TEXT NOT NULL REFERENCES spaces(space_id) ON DELETE CASCADE,
    mime_type  TEXT NOT NULL,
    size_bytes BIGINT NOT NULL,
    ref_count  BIGINT NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_assets_space ON assets(space_id);

INSERT INTO schema_migrations (version, applied_at) VALUES (2, 0)
    ON CONFLICT (version) DO NOTHING;
