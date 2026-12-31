CREATE TABLE locations (
    id BIGINT PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    city VARCHAR(255) NOT NULL,
    state VARCHAR(64) NOT NULL,
    phone VARCHAR(64) NOT NULL
);

CREATE TABLE makes (
    id BIGINT PRIMARY KEY,
    name VARCHAR(255) NOT NULL UNIQUE,
    country VARCHAR(255) NOT NULL
);

CREATE TABLE models (
    id BIGINT PRIMARY KEY,
    make_id BIGINT NOT NULL REFERENCES makes(id),
    name VARCHAR(255) NOT NULL,
    body_style VARCHAR(64) NOT NULL,
    UNIQUE (make_id, name)
);

CREATE TABLE vehicles (
    id VARCHAR(36) PRIMARY KEY,
    vin VARCHAR(32) NOT NULL UNIQUE,
    model_id BIGINT NOT NULL REFERENCES models(id),
    location_id BIGINT NOT NULL REFERENCES locations(id),
    year BIGINT NOT NULL,
    color VARCHAR(128) NOT NULL,
    mileage BIGINT NOT NULL,
    price_cents BIGINT NOT NULL,
    `condition` VARCHAR(32) NOT NULL CHECK (`condition` IN ('new', 'used', 'certified')),
    fuel VARCHAR(32) NOT NULL CHECK (fuel IN ('gasoline', 'hybrid', 'electric', 'diesel')),
    status VARCHAR(32) NOT NULL DEFAULT 'available'
        CHECK (status IN ('available', 'reserved', 'sold', 'in_service')),
    featured BOOLEAN NOT NULL DEFAULT FALSE,
    notes TEXT,
    listed_at VARCHAR(32) NOT NULL DEFAULT (DATE_FORMAT(UTC_TIMESTAMP(), '%Y-%m-%dT%H:%i:%sZ'))
);

CREATE TABLE salespeople (
    id BIGINT PRIMARY KEY,
    location_id BIGINT NOT NULL REFERENCES locations(id),
    full_name VARCHAR(255) NOT NULL,
    email VARCHAR(255) NOT NULL UNIQUE,
    active BOOLEAN NOT NULL DEFAULT TRUE
);

CREATE TABLE customers (
    id VARCHAR(36) PRIMARY KEY,
    full_name VARCHAR(255) NOT NULL,
    email VARCHAR(255) NOT NULL UNIQUE,
    phone VARCHAR(64)
);

CREATE TABLE test_drives (
    id VARCHAR(36) PRIMARY KEY,
    vehicle_id VARCHAR(36) NOT NULL REFERENCES vehicles(id),
    customer_id VARCHAR(36) NOT NULL REFERENCES customers(id),
    salesperson_id BIGINT REFERENCES salespeople(id),
    scheduled_for VARCHAR(64) NOT NULL,
    status VARCHAR(32) NOT NULL DEFAULT 'scheduled'
        CHECK (status IN ('scheduled', 'completed', 'cancelled'))
);

CREATE TABLE sales (
    id VARCHAR(36) PRIMARY KEY,
    vehicle_id VARCHAR(36) NOT NULL UNIQUE REFERENCES vehicles(id),
    customer_id VARCHAR(36) NOT NULL REFERENCES customers(id),
    salesperson_id BIGINT NOT NULL REFERENCES salespeople(id),
    sale_price_cents BIGINT NOT NULL,
    sold_at VARCHAR(32) NOT NULL DEFAULT (DATE_FORMAT(UTC_TIMESTAMP(), '%Y-%m-%dT%H:%i:%sZ'))
);
