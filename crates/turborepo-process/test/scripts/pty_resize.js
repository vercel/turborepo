process.stdout.write(
  `init:${process.stdout.rows ?? 0}x${process.stdout.columns ?? 0}\n`
);

if (process.stdout.isTTY) {
  process.stdout.on("resize", () => {
    process.stdout.write(
      `resize:${process.stdout.rows}x${process.stdout.columns}\n`
    );
  });
}

process.stdout.write("ready\n");

let exited = false;
function finish() {
  if (exited) {
    return;
  }
  exited = true;
  clearTimeout(timeout);
  process.stdout.write("done\n", () => {
    process.exit(0);
  });
}

const timeout = setTimeout(() => {
  process.exit(1);
}, 15000);

process.on("SIGINT", finish);

let stdinBuffer = "";
process.stdin.setEncoding("utf8");
process.stdin.on("error", () => {});
process.stdin.on("data", (chunk) => {
  stdinBuffer += chunk;
  if (stdinBuffer.includes("exit")) {
    finish();
  }
});
process.stdin.resume();
