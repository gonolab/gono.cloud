-- When an order was paid: the MySQL twin of `../sqlite/0101_order_paid_at.sql`, which explains
-- the column.

ALTER TABLE orders ADD COLUMN paid_at BIGINT NULL;
UPDATE orders SET paid_at = updated_at WHERE status IN ('paid', 'refunded');
