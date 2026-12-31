# Car Dealership (Python + MySQL)

Minimal HTTP web app showcasing `rpcql` with the `mysql` dialect in Python (`pymysql` DB-API 2.0 + `python/rpcqlmysql` `ctypes` planner).

## Prerequisites

Build `rpcql-mysql` and the CLI tools from the repository root:

```sh
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
```

Install `pymysql` (e.g. `pip install pymysql`).

## Regenerate clients

```sh
../../../../target/debug/rpcql gen
```

## Run

Create an empty MySQL/MariaDB database (e.g. `car_dealership`), then:

```sh
DATABASE_URL='mysql://root@127.0.0.1:3306/car_dealership' \
  PYTHONPATH=src:../../../../python/rpcqlmysql \
  python3 main.py --setup
```
