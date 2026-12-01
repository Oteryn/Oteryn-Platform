WITH candidates AS (
 SELECT e.kind,e.key,e.data,
 COALESCE(e.data->'definition',e.data->'declaration',e.data#>'{bundle,spell}',e.data) body
 FROM world_entities e
 JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
 WHERE e.version_id=$4::uuid AND e.publishable AND e.kind IN ('Item','Creature','NPC','Spell','Quest','Loot','Achievement','Area')
)
SELECT kind,key FROM candidates
-- Mirror the public title's precedence for candidate selection. Every SQL hit
-- still requires a current public read and a match against its approved title.
LEFT JOIN LATERAL (
 SELECT field #>> '{}' AS title
 FROM (VALUES
     (1,data#>'{authoring,profile,details,display_name}'),
     (2,body->'names'->$3::text),
     (3,CASE WHEN jsonb_typeof(body->'names'->$3::text) IS DISTINCT FROM 'string' THEN body->'display_name' END),
     (4,CASE WHEN jsonb_typeof(body->'names'->$3::text) IS DISTINCT FROM 'string' THEN body->'name' END),
     (5,CASE WHEN body#>>'{semantics,presentation,state}'='KNOWN'
              AND body#>>'{semantics,presentation,value,name,state}'='KNOWN'
             THEN body#>'{semantics,presentation,value,name,value}' END)
 ) AS names(priority,field)
 WHERE jsonb_typeof(field)='string'
   AND octet_length(field #>> '{}') BETWEEN 1 AND 256
   AND (field #>> '{}') COLLATE "C" !~ U&'[\0001-\001F\007F-\009F]'
 ORDER BY priority LIMIT 1
) AS presentation ON true
WHERE to_tsvector('simple',key || ' ' || COALESCE(presentation.title,'')) @@ plainto_tsquery('simple',$1)
ORDER BY kind COLLATE "C",key COLLATE "C" LIMIT 21 OFFSET $2
