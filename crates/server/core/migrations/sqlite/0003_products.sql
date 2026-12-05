-- Products get classes (server 3.1.0; `crates/server/core/src/products.rs`).
-- `../mysql/0003_products.sql` is its MySQL twin.
--
-- Desk Show registered its devices as `input-show` until 3.1.0, and `input-show` is now Input
-- Show's licence-only product, which has no remote access. Every `input-show` device of a 3.x
-- server is Desk Show's (Input Show itself has had no remote access since its 1.35), so they
-- become `desk-show`, and so do the registrations in progress. The audit log keeps what was
-- recorded then.
UPDATE devices SET product = 'desk-show' WHERE product = 'input-show';
UPDATE login_flows SET device_product = 'desk-show' WHERE device_product = 'input-show';

-- The product of the device an event is about: a device hears the events of its own product
-- only. NULL for the events from before 3.1.0, which every device hears, as it did then.
ALTER TABLE device_events ADD COLUMN product TEXT;
