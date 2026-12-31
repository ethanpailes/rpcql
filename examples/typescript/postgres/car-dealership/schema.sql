CREATE TYPE vehicle_condition AS ENUM ('new', 'used', 'certified');
CREATE TYPE vehicle_status AS ENUM ('available', 'reserved', 'sold', 'in_service');
CREATE TYPE fuel_type AS ENUM ('gasoline', 'hybrid', 'electric', 'diesel');
CREATE TYPE test_drive_status AS ENUM ('scheduled', 'completed', 'cancelled');

CREATE TABLE locations (
    id BIGINT PRIMARY KEY,
    name TEXT NOT NULL,
    city TEXT NOT NULL,
    state TEXT NOT NULL,
    phone TEXT NOT NULL
);

CREATE TABLE makes (
    id BIGINT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    country TEXT NOT NULL
);

CREATE TABLE models (
    id BIGINT PRIMARY KEY,
    make_id BIGINT NOT NULL REFERENCES makes(id),
    name TEXT NOT NULL,
    body_style TEXT NOT NULL,
    UNIQUE (make_id, name)
);

CREATE TABLE vehicles (
    id UUID PRIMARY KEY,
    vin TEXT NOT NULL UNIQUE,
    model_id BIGINT NOT NULL REFERENCES models(id),
    location_id BIGINT NOT NULL REFERENCES locations(id),
    year INTEGER NOT NULL,
    color TEXT NOT NULL,
    mileage BIGINT NOT NULL,
    price_cents BIGINT NOT NULL,
    condition vehicle_condition NOT NULL,
    fuel fuel_type NOT NULL,
    status vehicle_status NOT NULL DEFAULT 'available',
    featured BOOLEAN NOT NULL DEFAULT FALSE,
    notes TEXT,
    listed_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE salespeople (
    id BIGINT PRIMARY KEY,
    location_id BIGINT NOT NULL REFERENCES locations(id),
    full_name TEXT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    active BOOLEAN NOT NULL DEFAULT TRUE
);

CREATE TABLE customers (
    id UUID PRIMARY KEY,
    full_name TEXT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    phone TEXT
);

CREATE TABLE test_drives (
    id UUID PRIMARY KEY,
    vehicle_id UUID NOT NULL REFERENCES vehicles(id),
    customer_id UUID NOT NULL REFERENCES customers(id),
    salesperson_id BIGINT REFERENCES salespeople(id),
    scheduled_for TIMESTAMPTZ NOT NULL,
    status test_drive_status NOT NULL DEFAULT 'scheduled'
);

CREATE TABLE sales (
    id UUID PRIMARY KEY,
    vehicle_id UUID NOT NULL UNIQUE REFERENCES vehicles(id),
    customer_id UUID NOT NULL REFERENCES customers(id),
    salesperson_id BIGINT NOT NULL REFERENCES salespeople(id),
    sale_price_cents BIGINT NOT NULL,
    sold_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
