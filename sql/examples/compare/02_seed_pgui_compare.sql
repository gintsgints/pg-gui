-- Step 2 of the Compare Schemas sample: run on the pgui_compare connection
-- (see 01_create_database.sql). Builds an `app` schema close to pgui_test's
-- but drifted, so Compare Schemas — in either direction — has one of each
-- kind of difference to report:
--
--   customers        email retyped (varchar(200)), signed_up missing,
--                    phone added, table comment added
--   orders           status default changed, idx_orders_created_at missing,
--                    idx_orders_status added
--   order_events     missing
--   feature_flags    identical
--   audit_log        only here
--   add              identical
--   place_order      different body (writes no order_events row)
--   customer_order_summary  missing
--   order_count      only here
--   paid_orders      view, only here
--
-- A few rows only: the point is the schema, not the data.

-- Extensions are per database; without this the debugger cannot step
-- place_order here (pldbg_create_listener() does not exist).
CREATE EXTENSION IF NOT EXISTS pldbgapi;

CREATE SCHEMA app;

ALTER ROLE pgui IN DATABASE pgui_compare SET search_path TO app, public;

CREATE TABLE app.customers (
    id serial PRIMARY KEY,
    name text NOT NULL,
    email varchar(200),
    country char(2) NOT NULL,
    phone text
);

COMMENT ON TABLE app.customers IS 'People who place orders.';

CREATE TABLE app.orders (
    id serial PRIMARY KEY,
    customer_id integer NOT NULL REFERENCES app.customers (id),
    amount numeric(10, 2) NOT NULL,
    status text NOT NULL DEFAULT 'new',
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX idx_orders_customer_id ON app.orders (customer_id);
CREATE INDEX idx_orders_status ON app.orders (status);

CREATE TABLE app.feature_flags (
    id serial PRIMARY KEY,
    name text NOT NULL,
    enabled boolean NOT NULL DEFAULT FALSE
);

CREATE TABLE app.audit_log (
    id bigserial PRIMARY KEY,
    table_name text NOT NULL,
    action text NOT NULL,
    logged_at timestamptz NOT NULL DEFAULT now()
);

CREATE OR REPLACE FUNCTION app.add(a int, b int)
RETURNS int
LANGUAGE plpgsql
AS $$
DECLARE
    total int := 0;
    i     int;
BEGIN
    total := a;                 -- set a breakpoint here
    FOR i IN 1..b LOOP
        total := total + 1;     -- step through the loop, watch `total`
    END LOOP;
    RETURN total;
END;
$$;

CREATE OR REPLACE PROCEDURE app.place_order(
    IN p_customer_id integer,
    IN p_amount numeric,
    INOUT p_order_id integer DEFAULT NULL
)
LANGUAGE plpgsql
AS $$
BEGIN
    INSERT INTO app.orders (customer_id, amount)
    VALUES (p_customer_id, p_amount)
    RETURNING id INTO p_order_id;
END;
$$;

CREATE OR REPLACE FUNCTION app.order_count(p_customer_id integer)
RETURNS bigint
LANGUAGE sql
STABLE
AS $$
    SELECT count(*) FROM app.orders WHERE customer_id = p_customer_id;
$$;

CREATE VIEW app.paid_orders AS
SELECT o.id, o.customer_id, c.name AS customer_name, o.amount, o.created_at
FROM app.orders AS o
JOIN app.customers AS c ON c.id = o.customer_id
WHERE o.status = 'paid';

INSERT INTO app.customers (name, email, country, phone)
VALUES
    ('Customer 1', 'customer1@example.com', 'LV', '+371 2000 0001'),
    ('Customer 2', NULL, 'DE', NULL),
    ('Customer 3', 'customer3@example.com', 'US', '+1 555 0103');

INSERT INTO app.orders (customer_id, amount, status)
VALUES (1, 19.99, 'paid'), (1, 5.00, 'new'), (3, 120.00, 'paid');

INSERT INTO app.feature_flags (name, enabled)
VALUES ('dark_mode', TRUE), ('beta_exports', FALSE);
