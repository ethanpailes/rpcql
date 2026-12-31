INSERT INTO locations (id, name, city, state, phone) VALUES
    (1, 'Downtown Showroom', 'Portland', 'OR', '503-555-0100'),
    (2, 'Eastside Auto Mall', 'Beaverton', 'OR', '503-555-0142'),
    (3, 'Northside EV Center', 'Vancouver', 'WA', '360-555-0188');

INSERT INTO makes (id, name, country) VALUES
    (1, 'Toyota', 'Japan'),
    (2, 'Honda', 'Japan'),
    (3, 'Ford', 'USA'),
    (4, 'Rivian', 'USA');

INSERT INTO models (id, make_id, name, body_style) VALUES
    (1, 1, 'Camry', 'sedan'),
    (2, 1, 'RAV4', 'suv'),
    (3, 2, 'Civic', 'sedan'),
    (4, 3, 'F-150', 'truck'),
    (5, 4, 'R1S', 'suv');

INSERT INTO vehicles (
    id, vin, model_id, location_id, year, color, mileage, price_cents,
    `condition`, fuel, status, featured, notes, listed_at
) VALUES
    (
        '00000000-0000-4000-8000-000000000101', '4T1G11AK5PU100001',
        1, 1, 2024, 'Celestial Silver', 1200, 3150000,
        'new', 'hybrid', 'available', TRUE, 'Cold-weather package included.',
        '2026-01-10T10:00:00Z'
    ),
    (
        '00000000-0000-4000-8000-000000000102', '2T3P1RFV8NW200002',
        2, 1, 2022, 'Blueprint', 28400, 2990000,
        'certified', 'hybrid', 'available', FALSE, 'One owner, full dealer service history.',
        '2026-01-12T14:30:00Z'
    ),
    (
        '00000000-0000-4000-8000-000000000103', '2HGFE2F59NH300003',
        3, 2, 2021, 'Sonic Gray', 41200, 2190000,
        'used', 'gasoline', 'available', FALSE, NULL,
        '2026-01-14T09:15:00Z'
    ),
    (
        '00000000-0000-4000-8000-000000000104', '1FTFW1E84PFA40004',
        4, 2, 2023, 'Antimatter Blue', 15800, 4890000,
        'certified', 'gasoline', 'available', TRUE, 'Max trailer tow package.',
        '2026-01-15T16:45:00Z'
    ),
    (
        '00000000-0000-4000-8000-000000000105', '7PDSGABA9RN500005',
        5, 1, 2025, 'Forest Green', 45, 7950000,
        'new', 'electric', 'available', TRUE, 'Quad-motor AWD, large pack.',
        '2026-01-18T11:20:00Z'
    ),
    (
        '00000000-0000-4000-8000-000000000106', '4T1B11HK2LU600006',
        1, 1, 2020, 'Midnight Black', 52100, 1980000,
        'used', 'gasoline', 'sold', FALSE, NULL,
        '2025-12-01T08:00:00Z'
    );

INSERT INTO salespeople (id, location_id, full_name, email, active) VALUES
    (1, 1, 'Maya Lin', 'maya.lin@example.com', TRUE),
    (2, 1, 'Devon Brooks', 'devon.brooks@example.com', TRUE),
    (3, 2, 'Elena Rostova', 'elena.rostova@example.com', TRUE),
    (4, 2, 'Samir Patel', 'samir.patel@example.com', FALSE);

INSERT INTO customers (id, full_name, email, phone) VALUES
    ('00000000-0000-4000-8000-000000000201', 'Jordan Taylor', 'jordan@example.com', '503-555-0191'),
    ('00000000-0000-4000-8000-000000000202', 'Alex Rivera', 'alex@example.com', NULL);

INSERT INTO test_drives (id, vehicle_id, customer_id, salesperson_id, scheduled_for, status) VALUES
    (
        '00000000-0000-4000-8000-000000000301',
        '00000000-0000-4000-8000-000000000105',
        '00000000-0000-4000-8000-000000000202',
        NULL,
        '2026-02-02T15:00:00Z',
        'scheduled'
    );

INSERT INTO sales (id, vehicle_id, customer_id, salesperson_id, sale_price_cents, sold_at) VALUES
    (
        '00000000-0000-4000-8000-000000000401',
        '00000000-0000-4000-8000-000000000106',
        '00000000-0000-4000-8000-000000000201',
        1,
        1920000,
        '2026-01-05T17:30:00Z'
    );
