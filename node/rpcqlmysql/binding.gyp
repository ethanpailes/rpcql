{
  "targets": [
    {
      "target_name": "rpcqlmysql",
      "sources": ["src/addon.c"],
      "include_dirs": ["../../rpcql-mysql/include"],
      "libraries": [
        "-L<(module_root_dir)/../../target/debug",
        "-L<(module_root_dir)/../../target/release",
        "-lrpcql_mysql"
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
