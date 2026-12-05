# After you edit this file, run `scripts/generate-capnp.sh` to update
# `proto_capnp.rs`.
@0xe1dde60149aeb063;

struct TaskHashable {
    globalHash @0 :Text;
    taskDependencyHashes @1 :List(Text);
    packageDir @2 :Text;
    hashOfFiles @3 :Text;
    externalDepsHash @4 :Text;

    task @5 :Text;
    outputs @6 :TaskOutputs;
    passThruArgs @7 :List(Text);
    env @8 :List(Text);
    resolvedEnvVars @9 :List(Text);
    passThruEnv @10 :List(Text);
    envMode @11 :EnvMode;
    # The task's resolved `command` override argv, empty when none applies.
    # Changing what a task runs must invalidate its cached results.
    commandOverride @12 :List(Text);
    # Distinguishes an opt-out (explicit no-op) from no override at all.
    commandOptOut @13 :Bool;
    # The resolved `experimentalCI` value encoded as JSON when configured.
    experimentalCi @14 :Text;
    # The arguments the run adds to the command the toolchain resolves (the
    # `--exclude`s of the affected tests), empty when it adds none.
    addedArgs @15 :List(Text);
    # The digest of the selection of test files the run hands the task's test
    # runner, unset when it hands over none.
    testSelection @16 :Text;

    enum EnvMode {
      loose @0;
      strict @1;
    }
}

struct TaskOutputs {
    inclusions @0 :List(Text);
	exclusions @1 :List(Text);
}

struct GlobalHashable {
  globalCacheKey @0 :Text;
  globalFileHashMap @1 :List(Entry);
  rootExternalDepsHash @2 :Text;
  rootInternalDepsHash @3 :Text;
  env @4 :List(Text);
  resolvedEnvVars @5 :List(Text);
  passThroughEnv @6 :List(Text);
  envMode @7 :EnvMode;
  frameworkInference @8 :Bool;
  engines @9 :List(Entry);
  globalConfiguration @10 :Bool;


  enum EnvMode {
    loose @0;
    strict @1;
  }

  struct Entry {
    key @0 :Text;
    value @1 :Text;
  }
}

struct FileHashes {
  fileHashes @0 :List(Entry);

  struct Entry {
    key @0 :Text;
    value @1 :Text;
  }
}
