# Game analytics rollup query

The signed envelope retains contract `oteryn.admin-control.v1`. Use operation
`analytics.query` at operation version 2 for Activity or Operations. The request and result
bodies are closed, as defined by the schemas in this directory. Version 1 of
the operation continues to serve the seven economy query variants. Platform
must register `analytics.catalog` version 1 and `analytics.query` version 2
before an agent advertises Activity. Each query gets a fresh operation ID.
Dry runs return a null result.

The target is a single permitted World. The timestamps bound a half-open UTC
range and align to the selected minute, hour or day grain. Limits are 400 days
and 10,000 buckets. The result supplies the applied filters, the metric revision
and the latest materialized frontier for the World. A missing frontier is null.
Empty rows have `UNKNOWN` coverage. Populated rows have `PARTIAL` coverage
because observing some GameNode streams cannot prove coverage of the full World.
A missing bucket therefore represents missing evidence. A zero in an emitted
bucket is a measurement over available evidence. The online sample is null
when no observed stream covers its exact bucket start.

| Query | Value |
| --- | --- |
| `players_online` | Playable session count at the bucket start. |
| `ccu_peak` | Exact maximum of observed concurrent playable intervals in the bucket. |
| `dau` | Distinct epoch-scoped accounts with positive observed session overlap on a UTC day. This query requires day grain. |
| `session_length` | Truncated mean elapsed milliseconds over paired sessions that ended in the bucket. `samples` is the number of paired sessions and the value is null when that number is zero. `length_bins` has counts for durations below one minute, one to five, five to 30, 30 to 60, and 60 minutes or longer, with exclusive upper bounds. |
| `queue_drops` | Sum of producer queue-full, spool-full and failed-publication drop increments detected by the worker. Buckets use the reporting heartbeat time. |

Session intervals are half-open and bounded by their producer's observed
frontier. An old session generation cannot close another generation. A day
that spans privacy epochs counts each epoch's actor separately. Values and
sample sizes use decimal strings. The agent reports only aggregate values.
