{
  description = "Reproducible reference builds of flutter_libmwc's Rust library";

  inputs.dnix.url = "github:cypherstack/dnix/dd14d70b96c988f0b15327ad036b7286efe7240e";

  outputs = { self, dnix, ... }: dnix.lib.package {
    src = self;
    config = ./dnix.json;
  };
}
