use ampc_anon_stats::{
    AnonStatsContext, AnonStatsOperation, AnonStatsOrientation, AnonStatsOrigin, AnonStatsStore,
};
use eyre::Result;
use sqlx::PgPool;

#[sqlx::test(migrations = "./anon_stats_migrations")]
#[ignore = "requires DATABASE_URL pointing to PostgreSQL"]
async fn persists_10_000_di_rows_per_orientation(pool: PgPool) -> Result<()> {
    let store = AnonStatsStore {
        pool,
        schema_name: "public".to_owned(),
    };
    let rows: Vec<_> = (0..10_000)
        .map(|id| (id, 20, false, false, (id as u16, 0u16)))
        .collect();
    let expected: Vec<_> = rows
        .iter()
        .map(|&(id, _, _, _, bundle)| (id, bundle))
        .collect();
    let operation = AnonStatsOperation::Uniqueness;

    for orientation in [AnonStatsOrientation::Normal, AnonStatsOrientation::Mirror] {
        let origin = AnonStatsOrigin {
            side: None,
            orientation,
            context: AnonStatsContext::DI,
        };
        store
            .insert_anon_stats_batch_2d_di(&rows, origin, operation)
            .await?;
        let (_, persisted) = store
            .get_available_anon_stats_2d_di::<(u16, u16)>(
                origin,
                operation,
                20,
                false,
                false,
                rows.len() + 1,
            )
            .await?;
        assert_eq!(persisted, expected);
    }
    Ok(())
}
