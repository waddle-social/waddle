use super::begin_raw_ingress_writer;
use crate::db::{Database, DatabaseConfig, DatabaseDriver};
use crate::ingress::test_support::IngressFixture;
use crate::ingress_substrate::EnteredTransaction;
use crate::ingress_substrate::{
    self, EffectReceiptKind, IngressSubstrateError, PostgresIngressSubstrate,
};
use waddle_xmpp::ingress::{MessageKey, SemanticDigest};

#[tokio::test]
async fn sqlite_raw_writer_preserves_standalone_store() {
    let db = Database::in_memory("raw-writer-standalone")
        .await
        .expect("SQLite");
    let mut tx = begin_raw_ingress_writer(&db)
        .await
        .expect("standalone writer");
    tx.execute("CREATE TABLE raw_writer_probe (id integer)", ())
        .await
        .expect("create probe");
    tx.execute("INSERT INTO raw_writer_probe VALUES (1)", ())
        .await
        .expect("standalone write");
    tx.commit().await.expect("standalone commit");
}
