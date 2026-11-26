//! 码札云空间 API 的模型与传输无关接口（CLOUD-SPEC，C1）。
//!
//! 本 crate 是纯 Rust 契约层：定义实体、类型化 ID、统一错误、写接口幂等键、
//! 多级文件夹防环规则与同步客户端 trait。**不依赖网络 IO、async runtime、GUI
//! 或具体 HTTP 框架**；HTTP 适配器由服务端/客户端的其它 crate 实现。
//!
//! Local-only 模式（D118）下，上层不得构造 `CloudClient`，也不得触发本 crate
//! 的任何请求路径；本 crate 本身不启动线程、不读写文件、不访问环境变量。

pub mod client;
pub mod content;
pub mod error;
pub mod folder;
pub mod id;
pub mod import_export;
pub mod model;
pub mod shares;

// 扁平重导出，方便服务端与客户端只依赖一个 crate 路径即可使用冻结契约。
pub use client::{
    CloudClient, ContentUpdate, CreateDocumentRequest, CreateFolderRequest, CreateShareRequest,
    CreateSpaceRequest, DeviceCode, DeviceTokenRequest, ImportRequest, LoginRequest,
    RegisterRequest, UpdateDocumentRequest, UpdateFolderRequest, UpdateSpaceRequest,
    decode_import_bytes, encode_import_bytes,
};
pub use content::{
    MAX_CONTENT_FRAME_BYTES, MAX_CONTENT_FRAMES, MAX_STATE_VECTOR_BYTES, content_etag,
    decode_state_vector_param, encode_state_vector_param, validate_content_frames,
    validate_state_vector,
};
pub use error::CloudApiError;
pub use folder::would_create_cycle;
pub use id::{
    DocUuid, FolderId, IdempotencyKey, MAX_ID_LEN, MAX_IDEMPOTENCY_KEY_LEN, SHARE_TOKEN_MAX_LEN,
    SHARE_TOKEN_MIN_ENTROPY_BITS, SHARE_TOKEN_MIN_LEN, ShareToken, SpaceId, UserId,
};
pub use import_export::{
    ConflictPolicy, ExportFormat, ImportConflict, ImportEntry, ImportPlanResponse, ImportResult,
    MANIFEST_VERSION, ManifestAsset, ManifestDocument, PlannedAsset, PlannedDocument,
    SpaceManifest,
};
pub use model::{
    AccountStatus, Asset, AuditLog, CONTENT_PROTOCOL, CloudSpace, Credential, CredentialKind,
    DeletedEntity, DocBody, Document, Folder, InstanceConfig, IssuedToken, KnowledgeBase,
    LocalAccount, MAX_SEARCH_QUERY_CHARS, Revision, RevisionSummary, RunMode, SearchHit,
    SearchScope, ShareLink, SharePermission, SpaceRole, Trash, TrashEntryView, UsageReport,
    Visibility, validate_search_query,
};
pub use shares::{CreatedShare, hash_share_token, validate_share_request};
