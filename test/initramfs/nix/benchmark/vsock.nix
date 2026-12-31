{ stdenv }:
stdenv.mkDerivation {
  pname = "vsock-bench";
  version = "1";
  dontUnpack = true;
  # Read through the canonical source links before importing into the store.
  # Kernelet's staged source tree contains the dereferenced copies instead.
  source = builtins.readFile ../../src/benchmark/vsock/vsock_bench.c;
  header = builtins.readFile ../../src/benchmark/vsock/vsock-bench-matrix.h;
  passAsFile = [
    "source"
    "header"
  ];
  buildPhase = ''
    runHook preBuild
    cp "$sourcePath" vsock_bench.c
    cp "$headerPath" vsock-bench-matrix.h
    $CC -O2 -Wall -Wextra -o vsock_bench vsock_bench.c
    runHook postBuild
  '';
  installPhase = ''
    mkdir -p $out/bin
    cp vsock_bench $out/bin/
  '';
}
