-- Store service kind (docs/contracts/OTERYN_V2_STORE_SERVICE_KIND_AMENDMENT_2026-12-22.md).
-- Every stored value stays valid: each list only gains one value.
ALTER TABLE store_fulfilment_units
    DROP CONSTRAINT store_fulfilment_units_unit_kind_check,
    ADD CONSTRAINT store_fulfilment_units_unit_kind_check CHECK
        (unit_kind IN ('PREMIUM_TIME','COSMETIC','ITEM','SERVICE')),
    DROP CONSTRAINT store_fulfilment_units_state_check,
    ADD CONSTRAINT store_fulfilment_units_state_check CHECK
        (state IN ('DELIVERY_PENDING','DELIVERED','CLAIM_PENDING','CLAIMED','REVOKED','RECLAIMED',
                   'MANUAL_REVIEW','REVERSAL_PARTIAL','REFUNDED')),
    -- Only a service is refunded in full by its own delivery receipt.
    ADD CONSTRAINT store_fulfilment_units_refunded_check CHECK
        (state<>'REFUNDED' OR unit_kind='SERVICE'),
    -- Coins of a refunded unit that the Wallet could not take. NULL: nothing owed.
    ADD COLUMN refund_owed bigint,
    ADD CONSTRAINT store_fulfilment_units_refund_owed_check CHECK
        (refund_owed IS NULL OR (refund_owed>0 AND state='REFUNDED'));

-- A portal name or sex change looks for an undecided Store change of its character.
CREATE INDEX store_fulfilment_units_character_changes ON store_fulfilment_units(grant_key,line_id)
    WHERE unit_kind='SERVICE'
      AND grant_key IN ('store:character-name-change','store:character-sex-change');

ALTER TABLE wallet_operations DROP CONSTRAINT wallet_operations_kind_check;
ALTER TABLE wallet_operations ADD CONSTRAINT wallet_operations_kind_check CHECK
    (kind IN ('transfer','adjustment','reserve','release','capture','store_purchase','top_up',
              'reward','staff_grant','settlement','debt_settlement','pass_purchase',
              'card_set_purchase','transfer_reversal','market_reversal','store_reversal'));
CREATE INDEX wallet_operations_store_reversals ON wallet_operations(reference_id)
    WHERE kind='store_reversal';
