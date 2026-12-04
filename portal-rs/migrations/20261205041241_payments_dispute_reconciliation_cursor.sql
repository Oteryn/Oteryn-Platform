-- Resume the bounded scan of locally open disputes across windows. A NULL
-- cursor starts a new sweep after the last page has been observed.
ALTER TABLE payment_reconciliation_runs ADD COLUMN dispute_cursor text;
