-- One row for each problem that is open, or fixed before its email could go.
CREATE TABLE base_monitor_problems (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    key varchar(128) NOT NULL UNIQUE,
    title varchar(200) NOT NULL,
    body varchar(1000) NOT NULL,
    opened_at timestamptz NOT NULL DEFAULT now(),
    fixed_at timestamptz,
    mailed_at timestamptz
);
