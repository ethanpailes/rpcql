# Car Dealership (TypeScript / Node.js + MySQL)

Minimal HTTP web app showcasing `rpcql` with the `mysql` dialect in TypeScript (`mysql2/promise` + `node/rpcqlmysql` Node-API planner).

## Prerequisites

Build `rpcql-mysql`, the CLI tools, and the `node/rpcqlmysql` native addon from the repository root:

```sh
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
(cd node/rpcqlmysql && npm run build)
```

Install npm dependencies in this directory:

```sh
npm install
```

## Regenerate clients

```sh
../../../../target/debug/rpcql gen
```

## Build and run

Create an empty MySQL/MariaDB database (e.g. `car_dealership`), then:

```sh
npm run build
DATABASE_URL='mysql://root@127.0.0.1:3306/car_dealership' node dist/main.js --setup
```
