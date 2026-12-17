Dataflect patch (crates/driver): `Client::query_raw_with_result_formats` sends each parameter as text, for the
server to parse as the parameter's type, and lets the caller choose the result format of each column, as pgx does
for Go strings, so values can be read in the same text or binary form.
`Client::query_raw_with_result_formats_nullable` does the same with `None` for a NULL parameter, as pgx does for a
Go `nil`. `cancel_query_raw` waits for the server to close the cancel connection after writing the request, as libpq and pgx
do, instead of shutting it down and returning at once. Everything else is tokio-postgres 0.7.19 as
published.
