# Car Dealership (Java + MySQL)

Minimal HTTP web app showcasing `rpcql` with the `mysql` dialect in Java (JDBC + JDK 22+ FFM `java/rpcqlmysql` planner).

## Prerequisites

- JDK 22+ (with `--enable-native-access=ALL-UNNAMED`)
- Build `rpcql-mysql` and the CLI tools from the repository root:

```sh
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
```

- A MySQL JDBC driver JAR (e.g. `mysql-connector-j.jar` or `mariadb-java-client.jar`).

## Regenerate clients

```sh
../../../../target/debug/rpcql gen
```

## Compile and run

```sh
javac -d out \
  ../../../../java/rpcqlmysql/src/main/java/rpcqlmysql/*.java \
  src/main/java/rpcql/*.java \
  src/main/java/Main.java

DATABASE_URL='jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true' \
  java --enable-native-access=ALL-UNNAMED -cp out:/path/to/mysql-connector-j.jar Main --setup
```
