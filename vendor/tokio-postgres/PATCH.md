Dataflect patch (crates/driver): `Client::query_raw_with_result_formats` lets the caller choose the
result format of each column, as pgx does, so values can be read in the same text or binary form.
Everything else is tokio-postgres 0.7.19 as published.
