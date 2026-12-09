-- When an order was paid (`crates/server/core/src/orders.rs`, `fulfil`): a refund of add-on
-- seats, or of a renewal that renewed them (D43), restores the seats before it only when no
-- order paid after it changed them, which the order's id cannot tell (a renewal is placed days
-- before it is paid). Orders paid before this migration take their last change.
-- `../mysql/0101_order_paid_at.sql` is its MySQL twin.

ALTER TABLE orders ADD COLUMN paid_at INTEGER;
UPDATE orders SET paid_at = updated_at WHERE status IN ('paid', 'refunded');
