-- Keep the middle sale(s) as fractions through the strict 25% comparison.
SELECT subject.quantity, COALESCE(
    4 * abs($2::bigint * median.den - subject.quantity * median.num)
      > subject.quantity * median.num, false)
FROM bazaar_authority_assets subject
LEFT JOIN LATERAL (
    WITH prices AS (
        SELECT DISTINCT ON (sale.seller) sale.buyer, m.amount::numeric AS amount,
               a.quantity::numeric AS quantity
        FROM bazaar_history_market m
        JOIN bazaar_history_shares s ON s.public_id=m.id
        JOIN bazaar_history_settled sale ON sale.id=s.listing
        JOIN bazaar_authority_assets a ON a.listing_id=s.listing
        WHERE a.world_id=subject.world_id AND a.definition_key=subject.definition_key
          AND a.definition_revision=subject.definition_revision
          AND m.currency=($3::bazaar_currency)::text AND a.listing_id<>subject.listing_id
        ORDER BY sale.seller, sale.completed_at DESC, sale.id DESC
    ), ranked AS (
        SELECT *, row_number() OVER (ORDER BY amount::numeric(50,30)/quantity, buyer) AS pos,
               count(*) OVER () AS n
        FROM prices
    ), middle AS (
        SELECT max(amount) FILTER (WHERE pos=(n+1)/2) AS a,
               max(quantity) FILTER (WHERE pos=(n+1)/2) AS b,
               max(amount) FILTER (WHERE pos=(n+2)/2) AS c,
               max(quantity) FILTER (WHERE pos=(n+2)/2) AS d
        FROM ranked HAVING count(*)>=5 AND count(DISTINCT buyer)>=5
    )
    SELECT a*d+c*b AS num, 2*b*d AS den FROM middle
) median ON true
WHERE subject.listing_id=$1
