//! D133 导入 / 导出契约从 crate 根可见性与签名回归。

use mazha_cloud_api::{
    CloudClient, ConflictPolicy, DocUuid, ExportFormat, IdempotencyKey, ImportEntry,
    ImportPlanResponse, ImportRequest, ImportResult, MANIFEST_VERSION, SpaceId, SpaceManifest,
    decode_import_bytes, encode_import_bytes,
};

#[test]
fn d133_contract_is_reachable_from_crate_root() {
    assert_eq!(MANIFEST_VERSION, 1);

    let space_id = SpaceId::new("知识库-丙").unwrap();
    let doc_uuid = DocUuid::new("文档-uuid-丙").unwrap();
    let request = ImportRequest {
        space_id: space_id.clone(),
        dry_run: true,
        policy: ConflictPolicy::Rename,
        entries: vec![ImportEntry {
            path: "目录/文档.md".to_owned(),
            content: encode_import_bytes("中文\n".as_bytes()),
            doc_uuid: Some(doc_uuid.clone()),
        }],
        zip: None,
    };
    let json = serde_json::to_string(&request).unwrap();
    let decoded: ImportRequest = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, request);
    assert_eq!(
        decode_import_bytes(&encode_import_bytes(&[0xff, 0x00])).unwrap(),
        vec![0xff, 0]
    );
    assert_eq!(ExportFormat::Html.content_type(), "text/html; utf-8");

    let manifest = SpaceManifest {
        version: MANIFEST_VERSION,
        space_id: space_id.clone(),
        documents: Vec::new(),
        assets: Vec::new(),
    };
    let decoded: SpaceManifest =
        serde_json::from_str(&serde_json::to_string(&manifest).unwrap()).unwrap();
    assert_eq!(decoded, manifest);

    // 在 dyn 对象上解析四个新方法：接收者、参数与返回类型必须与冻结签名一致。
    // 传入 None 只为编译期检查，测试本身不发起任何请求。
    assert_new_methods_on_dyn::<dyn CloudClient>(
        None,
        &request,
        &IdempotencyKey::new("key-一").unwrap(),
        &doc_uuid,
        &space_id,
        ExportFormat::Md,
    );
}

/// 编译期验证新增的四个方法可通过 trait 对象调用，不执行真实请求。
fn assert_new_methods_on_dyn<C: CloudClient + ?Sized>(
    client: Option<&C>,
    req: &ImportRequest,
    key: &IdempotencyKey,
    doc_uuid: &DocUuid,
    space_id: &SpaceId,
    format: ExportFormat,
) {
    if let Some(client) = client {
        let _: Result<ImportPlanResponse, mazha_cloud_api::CloudApiError> = client.plan_import(req);
        let _: Result<ImportResult, mazha_cloud_api::CloudApiError> =
            client.import_documents(req, key);
        let _: Result<Vec<u8>, mazha_cloud_api::CloudApiError> =
            client.export_document(doc_uuid, format);
        let _: Result<Vec<u8>, mazha_cloud_api::CloudApiError> = client.export_space(space_id);
    }
}
