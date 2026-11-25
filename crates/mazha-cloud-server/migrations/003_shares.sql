-- 码札云空间 C4 文档级实时分享：只增不删，新增表与索引均幂等。
-- 目标只有 doc_uuid，不绑定 revision、不引用 space_id；权限首版固定 view。
-- token 明文从不入库，token_hash 为主键；撤销/过期即时失效，列表按哈希排序确定性输出。

CREATE TABLE IF NOT EXISTS shares (
    token_hash    TEXT PRIMARY KEY,
    doc_uuid      TEXT NOT NULL REFERENCES documents(doc_uuid) ON DELETE CASCADE,
    permission    TEXT NOT NULL,
    password_hash TEXT,
    expires_at    BIGINT,
    revoked_at    BIGINT,
    view_count    BIGINT NOT NULL DEFAULT 0,
    created_by    TEXT NOT NULL REFERENCES users(user_id)
);
CREATE INDEX IF NOT EXISTS idx_shares_doc ON shares(doc_uuid);

INSERT INTO schema_migrations (version, applied_at) VALUES (3, 0)
    ON CONFLICT (version) DO NOTHING;
