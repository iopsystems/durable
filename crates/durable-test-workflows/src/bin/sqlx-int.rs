use durable::sqlx;

fn main() -> anyhow::Result<()> {
    // Each integer width has to come back as the value that was selected,
    // including values that do not fit in the next smaller width.
    let row = sqlx::transaction("select integers", |mut conn| {
        sqlx::query(
            "SELECT 12345::int2 AS small, (-32768)::int2 AS small_min, 2000000000::int4 AS \
             medium, 5000000000::int8 AS large, 32768::int8 AS large_just_over_i16, 7::int8 AS \
             large_small_value, ARRAY[1, 32767]::int2[] AS small_array, ARRAY[1, \
             5000000000]::int8[] AS large_array",
        )
        .fetch_one(&mut conn)
    })?;

    assert_eq!(row.get::<i16, _>("small"), 12345);
    assert_eq!(row.get::<i16, _>("small_min"), i16::MIN);
    assert_eq!(row.get::<i32, _>("medium"), 2_000_000_000);
    assert_eq!(row.get::<i64, _>("large"), 5_000_000_000);
    assert_eq!(row.get::<i64, _>("large_just_over_i16"), 32768);
    assert_eq!(row.get::<i64, _>("large_small_value"), 7);
    assert_eq!(row.get::<Vec<i16>, _>("small_array"), vec![1, 32767]);
    assert_eq!(
        row.get::<Vec<i64>, _>("large_array"),
        vec![1, 5_000_000_000]
    );

    // count(*) is a bigint, and is the most common way to get one.
    let count: i64 = sqlx::transaction("count rows", |mut conn| {
        sqlx::query_scalar("SELECT count(*) FROM generate_series(1, 40000)").fetch_one(&mut conn)
    })?;
    assert_eq!(count, 40000);

    Ok(())
}
