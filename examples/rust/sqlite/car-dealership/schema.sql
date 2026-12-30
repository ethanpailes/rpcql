PRAGMA foreign_keys = ON;

CREATE TABLE locations (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    city TEXT NOT NULL,
    state TEXT NOT NULL,
    phone TEXT NOT NULL
);

CREATE TABLE makes (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    country TEXT NOT NULL
);

CREATE TABLE models (
    id INTEGER PRIMARY KEY,
    make_id INTEGER NOT NULL REFERENCES makes(id),
    name TEXT NOT NULL,
    body_style TEXT NOT NULL,
    UNIQUE (make_id, name)
);

CREATE TABLE vehicles (
    id TEXT PRIMARY KEY,
    vin TEXT NOT NULL UNIQUE,
    model_id INTEGER NOT NULL REFERENCES models(id),
    location_id INTEGER NOT NULL REFERENCES locations(id),
    year INTEGER NOT NULL,
    color TEXT NOT NULL,
    mileage INTEGER NOT NULL,
    price_cents INTEGER NOT NULL,
    condition TEXT NOT NULL CHECK (condition IN ('new', 'used', 'certified')),
    fuel TEXT NOT NULL CHECK (fuel IN ('gasoline', 'hybrid', 'electric', 'diesel')),
    status TEXT NOT NULL DEFAULT 'available'
        CHECK (status IN ('available', 'reserved', 'sold', 'in_service')),
    featured BOOLEAN NOT NULL DEFAULT FALSE,
    notes TEXT,
    listed_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

CREATE TABLE salespeople (
    id INTEGER PRIMARY KEY,
    location_id INTEGER NOT NULL REFERENCES locations(id),
    full_name TEXT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    active BOOLEAN NOT NULL DEFAULT TRUE
);

CREATE TABLE customers (
    id TEXT PRIMARY KEY,
    full_name TEXT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    phone TEXT
);

CREATE TABLE test_drives (
    id TEXT PRIMARY KEY,
    vehicle_id TEXT NOT NULL REFERENCES vehicles(id),
    customer_id TEXT NOT NULL REFERENCES customers(id),
    salesperson_id INTEGER REFERENCES salespeople(id),
    scheduled_for TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'scheduled'
        CHECK (status IN ('scheduled', 'completed', 'cancelled'))
);

CREATE TABLE sales (
    id TEXT PRIMARY KEY,
    vehicle_id TEXT NOT NULL UNIQUE REFERENCES vehicles(id),
    customer_id TEXT NOT NULL REFERENCES customers(id),
    salesperson_id INTEGER NOT NULL REFERENCES salespeople(id),
    sale_price_cents INTEGER NOT NULL,
    sold_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);
