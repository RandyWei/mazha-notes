-- 码札云空间 C1 初始 schema：只增不删，迁移版本由 PgStore::migrate 幂等登记。
-- 正文帧字段 frame 使用 bytea，为 C2 的 Yjs v1 内容协议预留，C1 不写入。

CREATE TABLE IF NOT EXISTS schema_migrations (
    version     INTEGER PRIMARY KEY,
    applied_at  BIGINT NOT NULL
);

-- 本地账号：不接 OIDC，首账号为管理员；密码存 Argon2id 完整哈希串。
CREATE TABLE IF NOT EXISTS users (
    user_id       TEXT PRIMARY KEY,
    username      TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    is_admin      BOOLEAN NOT NULL DEFAULT FALSE,
    status        TEXT NOT NULL DEFAULT 'active',
    created_at    BIGINT NOT NULL
);

-- 凭证只存 token_hash，明文只在创建响应返回一次。
CREATE TABLE IF NOT EXISTS credentials (
    credential_id TEXT PRIMARY KEY,
    user_id       TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    token_hash    TEXT NOT NULL UNIQUE,
    kind          TEXT NOT NULL,
    scopes        TEXT NOT NULL DEFAULT '[]',
    expires_at    BIGINT,
    revoked_at    BIGINT,
    created_at    BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_credentials_token_hash ON credentials(token_hash);
CREATE INDEX IF NOT EXISTS idx_credentials_user ON credentials(user_id);

-- 设备授权码：短码只展示一次，库里只有摘要；确认后换 device token。
CREATE TABLE IF NOT EXISTS device_codes (
    code_hash       TEXT PRIMARY KEY,
    verification_uri TEXT NOT NULL,
    user_id         TEXT,
    confirmed       BOOLEAN NOT NULL DEFAULT FALSE,
    consumed        BOOLEAN NOT NULL DEFAULT FALSE,
    expires_at      BIGINT NOT NULL,
    created_at      BIGINT NOT NULL
);

-- 知识库（顶层空间），角色另存 space_members，可见性不等于整库分享。
CREATE TABLE IF NOT EXISTS spaces (
    space_id      TEXT PRIMARY KEY,
    owner_user_id TEXT NOT NULL REFERENCES users(user_id),
    slug          TEXT NOT NULL UNIQUE,
    name          TEXT NOT NULL,
    description   TEXT NOT NULL DEFAULT '',
    icon          TEXT NOT NULL DEFAULT '',
    visibility    TEXT NOT NULL DEFAULT 'private',
    sort_order    INTEGER NOT NULL DEFAULT 0,
    archived      BOOLEAN NOT NULL DEFAULT FALSE,
    created_at    BIGINT NOT NULL,
    updated_at    BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_spaces_owner ON spaces(owner_user_id);

CREATE TABLE IF NOT EXISTS space_members (
    space_id TEXT NOT NULL REFERENCES spaces(space_id) ON DELETE CASCADE,
    user_id  TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    role     TEXT NOT NULL,
    PRIMARY KEY (space_id, user_id)
);

-- 多级文件夹：parent_id 自引用，防环在应用层 move_folder 中校验。
CREATE TABLE IF NOT EXISTS folders (
    folder_id  TEXT PRIMARY KEY,
    space_id   TEXT NOT NULL REFERENCES spaces(space_id) ON DELETE CASCADE,
    parent_id  TEXT REFERENCES folders(folder_id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_folders_space_parent ON folders(space_id, parent_id);

-- 文档：doc_uuid 恒定，改名/移动只改元数据；别名用 JSONB。
CREATE TABLE IF NOT EXISTS documents (
    doc_uuid   TEXT PRIMARY KEY,
    space_id   TEXT NOT NULL REFERENCES spaces(space_id) ON DELETE CASCADE,
    folder_id  TEXT REFERENCES folders(folder_id) ON DELETE SET NULL,
    title      TEXT NOT NULL,
    aliases    JSONB NOT NULL DEFAULT '[]'::jsonb,
    head       TEXT,
    revision   INTEGER NOT NULL DEFAULT 0,
    sort_order INTEGER NOT NULL DEFAULT 0,
    deleted_at BIGINT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_documents_space_folder ON documents(space_id, folder_id);
CREATE INDEX IF NOT EXISTS idx_documents_title ON documents(title);

-- C2 内容协议预留：Yjs v1 帧放 bytea，不放附件大字段。
CREATE TABLE IF NOT EXISTS doc_bodies (
    doc_uuid   TEXT PRIMARY KEY REFERENCES documents(doc_uuid) ON DELETE CASCADE,
    frame      BYTEA NOT NULL,
    etag       TEXT NOT NULL,
    updated_at BIGINT NOT NULL
);

-- 审计只记录动作和对象 ID，禁止写入 token/凭据/密码。
CREATE TABLE IF NOT EXISTS audit_log (
    audit_id      TEXT PRIMARY KEY,
    occurred_at   BIGINT NOT NULL,
    actor_user_id TEXT,
    action        TEXT NOT NULL,
    target_id     TEXT NOT NULL,
    ip            TEXT NOT NULL DEFAULT '',
    user_agent    TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_audit_occurred_at ON audit_log(occurred_at);

-- 软删除快照：恢复保留 doc_uuid 与后续分享链接。
CREATE TABLE IF NOT EXISTS trash (
    trash_id    TEXT PRIMARY KEY,
    entity_type TEXT NOT NULL,
    entity_id   TEXT NOT NULL,
    snapshot    JSONB NOT NULL,
    deleted_by  TEXT,
    deleted_at  BIGINT NOT NULL,
    purge_after BIGINT NOT NULL
);

-- 写接口幂等：同一身份 + 幂等键只执行一次，保存当时的响应。
CREATE TABLE IF NOT EXISTS idempotency (
    identity      TEXT NOT NULL,
    key_hash      TEXT NOT NULL,
    status        INTEGER NOT NULL DEFAULT 200,
    response_json TEXT NOT NULL,
    created_at    BIGINT NOT NULL,
    PRIMARY KEY (identity, key_hash)
);

INSERT INTO schema_migrations (version, applied_at) VALUES (1, 0)
    ON CONFLICT (version) DO NOTHING;
