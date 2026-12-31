package rpcqlmysql;

import java.util.List;

/** A planned MySQL SQL statement (`?` placeholders) and positional decoded parameters. */
public record PlannedSql(String sql, List<Object> params) {}
