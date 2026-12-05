-- Products get classes: the MySQL twin of `../sqlite/0003_products.sql`, which explains the
-- changes.

UPDATE devices SET product = 'desk-show' WHERE product = 'input-show';
UPDATE login_flows SET device_product = 'desk-show' WHERE device_product = 'input-show';

ALTER TABLE device_events ADD COLUMN product VARCHAR(32) NULL;
