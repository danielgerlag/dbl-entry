use super::*;
use dblentry::grpc::{
    pb::{self, dbl_entry_server::DblEntry},
    DblEntryService,
};
use dblentry::storage::StorageBackend;
use tonic::{Code, Request};

fn keyed<T>(key: &str, message: T) -> Request<T> {
    let mut req = Request::new(message);
    req.metadata_mut()
        .insert("idempotency-key", key.parse().unwrap());
    req
}

fn service(storage: Arc<dyn StorageBackend>) -> DblEntryService {
    let (executor, _) = setup_with_storage(storage.clone());
    DblEntryService::new(Arc::new(executor), storage)
}

fn exercise(open: impl Fn() -> Arc<dyn StorageBackend>, durable: bool) {
    let entity = format!("rpc{}", uuid::Uuid::new_v4().simple());
    let key = |suffix: &str| format!("{entity}-{suffix}");
    let mut api = service(open());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let raw = |text: &str| pb::ExecuteFqlRequest {
        query: text.into(),
        entity_id: entity.clone(),
    };
    let script = raw(
        "BEGIN; CREATE JOURNAL 2024-01-01, 3, 'discard' DEBIT @bank, CREDIT @capital; ROLLBACK;
        CREATE JOURNAL 2024-01-01, 10.01, 'deposit' DEBIT @bank, CREDIT @capital;
        GET balance(@bank,2024-01-01) AS amount;",
    );
    let journal = pb::CreateJournalRequest {
        entity_id: entity.clone(),
        date: "2024-01-01".into(),
        amount: "0.02".into(),
        description: "another".into(),
        dimensions: [("Desk".into(), "A".into()), ("Customer".into(), "B".into())].into(),
        operations: [("DEBIT", "bank"), ("CREDIT", "capital")]
            .into_iter()
            .map(|(side, acct)| pb::JournalOperation {
                op_type: side.into(),
                account: acct.into(),
                amount: None,
            })
            .collect(),
    };
    let original = rt.block_on(async {
        macro_rules! check_replay {
            ($rpc:ident,$request:expr) => {{
                let msg = $request;
                let key = key(stringify!($rpc));
                let first = api.$rpc(keyed(&key, msg.clone())).await.unwrap();
                let replay = api.$rpc(keyed(&key, msg)).await.unwrap();
                assert!(first.get_ref().success);
                assert_eq!(first.get_ref(), replay.get_ref());
                assert_eq!(
                    replay.metadata().get("idempotency-replayed").unwrap(),
                    "true"
                );
            }};
        }
        check_replay!(
            create_entity,
            pb::CreateEntityRequest {
                name: entity.clone()
            }
        );
        check_replay!(
            create_account,
            pb::CreateAccountRequest {
                entity_id: entity.clone(),
                id: "bank".into(),
                account_type: "ASSET".into()
            }
        );
        check_replay!(
            create_rate,
            pb::CreateRateRequest {
                entity_id: entity.clone(),
                id: "Prime".into()
            }
        );
        check_replay!(
            set_rate,
            pb::SetRateRequest {
                entity_id: entity.clone(),
                rate_id: "Prime".into(),
                value: "0.05".into(),
                date: "2024-01-01".into()
            }
        );
        let bad = api
            .execute_fql(keyed(&key("script"), script.clone()))
            .await
            .unwrap();
        assert!(!bad.get_ref().success);
        assert!(
            api.execute_fql(Request::new(raw("CREATE ACCOUNT @capital EQUITY;")))
                .await
                .unwrap()
                .get_ref()
                .success
        );
        let first = api
            .execute_fql(keyed(&key("script"), script.clone()))
            .await
            .unwrap();
        assert!(first.get_ref().success);
        assert_eq!(first.get_ref().journals_created, 1);
        assert_eq!(
            first.get_ref().results.last().unwrap().trim(),
            "amount: 10.01"
        );
        check_replay!(create_journal, journal.clone());
        first.into_inner()
    });
    if durable {
        drop(api);
        api = service(open());
    }
    rt.block_on(async {
        let retry = api
            .execute_fql(keyed(&key("script"), script.clone()))
            .await
            .unwrap();
        assert_eq!(retry.get_ref(), &original);
        assert_eq!(
            retry.metadata().get("idempotency-replayed").unwrap(),
            "true"
        );
        let mut changed = script.clone();
        changed.entity_id = "default".into();
        assert_eq!(
            api.execute_fql(keyed(&key("script"), changed))
                .await
                .unwrap_err()
                .code(),
            Code::AlreadyExists
        );
        assert_eq!(
            api.create_journal(keyed(&key("script"), journal.clone()))
                .await
                .unwrap_err()
                .code(),
            Code::AlreadyExists
        );
        let mut retry = journal.clone();
        retry.dimensions = journal.dimensions.into_iter().collect();
        assert_eq!(
            api.create_journal(keyed(&key("create_journal"), retry))
                .await
                .unwrap()
                .metadata()
                .get("idempotency-replayed")
                .unwrap(),
            "true"
        );
        let mut duplicate = keyed(&key("dup"), script.clone());
        duplicate
            .metadata_mut()
            .append("idempotency-key", "second".parse().unwrap());
        assert_eq!(
            api.execute_fql(duplicate).await.unwrap_err().code(),
            Code::InvalidArgument
        );
        assert_eq!(
            api.execute_fql(keyed("", script)).await.unwrap_err().code(),
            Code::InvalidArgument
        );
        let current = api
            .execute_fql(Request::new(raw(
                "GET balance(@bank,2024-01-01) AS amount;",
            )))
            .await
            .unwrap();
        assert_eq!(current.get_ref().results[0].trim(), "amount: 10.03");
        check_report_filters(&api, &entity).await;
    });
}

#[test]
fn grpc_memory() {
    exercise(|| Arc::new(InMemoryStorage::new()), false);
}

#[test]
fn grpc_sqlite_restart() {
    let path = std::env::temp_dir().join(format!("grpc-{}.db", uuid::Uuid::new_v4()));
    exercise(
        || Arc::new(dblentry_sqlite::SqliteStorage::new(path.to_str().unwrap()).unwrap()),
        true,
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore]
fn grpc_postgres_reconnect() {
    if postgres_available() {
        exercise(
            || Arc::new(dblentry_postgres::PostgresStorage::new(&pg_connection_string()).unwrap()),
            true,
        );
    }
}

async fn check_report_filters(api: &DblEntryService, entity: &str) {
    // Only the 0.02 journal carries Desk=A. The unfiltered total includes the 10.01 deposit.
    for (key, value, expected) in [
        (Some("Desk"), None, None),
        (None, Some("A"), None),
        (Some("Desk"), Some("A"), Some(("0.02", 1))),
        (None, None, Some(("10.03", 2))),
    ] {
        let balance = api
            .get_balance(Request::new(pb::GetBalanceRequest {
                entity_id: entity.into(),
                account_id: "bank".into(),
                date: "2024-01-01".into(),
                dimension_key: key.map(Into::into),
                dimension_value: value.map(Into::into),
            }))
            .await;
        let statement = api
            .get_statement(Request::new(pb::GetStatementRequest {
                entity_id: entity.into(),
                account_id: "bank".into(),
                from_date: "2024-01-01".into(),
                to_date: "2024-01-01".into(),
                dimension_key: key.map(Into::into),
                dimension_value: value.map(Into::into),
            }))
            .await;
        if let Some((amount, count)) = expected {
            assert_eq!(balance.unwrap().into_inner().balance, amount);
            assert_eq!(statement.unwrap().into_inner().transactions.len(), count);
        } else {
            assert_eq!(balance.unwrap_err().code(), Code::InvalidArgument);
            assert_eq!(statement.unwrap_err().code(), Code::InvalidArgument);
        }
    }
}
