CREATE INDEX outbox_dead_wallet_topup_due ON outbox (run_after, id)
    WHERE kind='wallet.top_up' AND state='dead'
      AND last_error IN ('top-up wallet refused', 'lease expired on final attempt',
                         'top-up checkout missing', 'top-up refund approved');
