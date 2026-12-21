use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub async fn enqueue(tx: &mut Transaction<'_, Postgres>, release: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO vellum_release_claims (release_id, identity_id, consent, subject_did, provider_subject)
         SELECT r.id, i.id, i.vellum_consent, i.vellum_did, i.provider_subject
         FROM releases r JOIN publishers p ON p.id = r.published_by_publisher_id
         JOIN publisher_identities i ON i.publisher_id = p.id
         WHERE r.id = $1 AND p.status = 'active' AND i.provider = 'github' AND i.vellum_consent IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM publisher_identities other
              WHERE other.publisher_id = p.id AND other.provider = 'github' AND other.id <> i.id)
         ON CONFLICT (release_id) DO NOTHING",
    )
    .bind(release)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
