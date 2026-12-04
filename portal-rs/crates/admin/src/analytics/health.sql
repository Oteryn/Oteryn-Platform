-- Each family is checked at its latest bucket eligible for the 24-hour release.
WITH expected AS (
    SELECT family,
           (($4::bigint - 86400) / bucket_seconds) * bucket_seconds AS bucket_end,
           bucket_seconds, $4::bigint - retention_seconds AS retained_after
    FROM jsonb_to_recordset($5::jsonb)
        AS family(family text, bucket_seconds bigint, retention_seconds bigint)
)
SELECT e.family, (e.bucket_end - e.bucket_seconds)::text AS bucket_start,
       e.bucket_end::text, e.retained_after::text, f.epoch::text, b.revision::text,
       w.cut::text AS complete_through,
       CASE WHEN w.observed <= $4::bigint + 2
            THEN greatest($4::bigint - w.observed, 0)::bigint END AS watermark_age_seconds,
       CASE WHEN g.id IS NULL THEN 'missing_baseline'
            WHEN w.world IS NULL THEN 'missing_watermark'
            WHEN w.conflict OR b.conflict THEN 'conflict'
            WHEN w.observed < $4::bigint - 120 OR w.observed > $4::bigint + 2
                 OR w.cut > w.observed THEN 'stale_watermark'
            WHEN w.cut < greatest(g.baseline_cut, e.bucket_end, b.observed) THEN 'awaiting_watermark'
            WHEN b.world IS NULL THEN 'missing_bucket'
            WHEN b.erased THEN 'erased'
            ELSE 'covered' END AS state,
       CASE WHEN b.conflict THEN 'conflict'
            WHEN b.erased THEN 'erased'
            WHEN b.revision > 1 THEN 'revised'
            WHEN b.revision = 1 THEN 'initial'
            ELSE 'unknown' END AS correction
FROM expected e
LEFT JOIN admin_analytics.fence f ON f.authority=$1 AND f.privacy_floor=$2
LEFT JOIN admin_analytics.generations g ON g.id=f.active_generation
    AND g.authority=f.authority AND g.epoch=f.epoch AND g.accepted_at IS NOT NULL
LEFT JOIN admin_analytics.watermarks w ON g.id IS NOT NULL
    AND w.authority=f.authority AND w.family=e.family AND w.world=$3
    AND w.epoch=f.epoch AND w.privacy=$2
LEFT JOIN admin_analytics.subjects b ON b.generation=g.id AND b.authority=f.authority
    AND b.family=e.family AND b.world=$3 AND b.epoch=f.epoch AND b.privacy=$2
    AND b.bucket_start=e.bucket_end - e.bucket_seconds AND b.bucket_end=e.bucket_end
ORDER BY e.family
