-- Mandates that pay postpaid bills and organizations' auto-renewal with their add-on seats:
-- the MySQL twin of `../sqlite/0085_bill_mandates.sql`, which explains the columns. MySQL 5.7
-- parses the column CHECKs and ignores them; 8.0.16 and later enforce them.

ALTER TABLE payment_mandates
    ADD COLUMN kind VARCHAR(8) NOT NULL DEFAULT 'plan' CHECK (kind IN ('plan', 'bills'));

ALTER TABLE orders
    ADD COLUMN seats INT NOT NULL DEFAULT 0 CHECK (seats BETWEEN 0 AND 49);

ALTER TABLE bills
    ADD COLUMN mandate_id BIGINT NULL,
    ADD COLUMN collection VARCHAR(16) NULL
        CHECK (collection IS NULL OR collection IN ('collecting', 'collected', 'failed', 'over_cap')),
    ADD INDEX bills_mandate (mandate_id, collection);
