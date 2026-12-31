{
  "targets": [
    {
      "target_name": "rpcqlsqlite",
      "sources": ["src/addon.c"],
      "include_dirs": ["../../rpcql-sqlite/include"],
      "libraries": [
        "-L<(module_root_dir)/../../target/debug",
        "-L<(module_root_dir)/../../target/release",
        "-lrpcql_sqlite"
      ],
      "conditions": [
        [
          "OS=='linux' or OS=='mac'",
          {
            "libraries": [
              "-Wl,-rpath,<(module_root_dir)/../../target/debug",
              "-Wl,-rpath,<(module_root_dir)/../../target/release"
            ]
          }
        ]
      ]
    }
  ]
}
