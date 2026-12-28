import supertest from "supertest";
import { describe, it, expect, jest } from "@jest/globals";
import { createServer } from "../server";

describe("Server", () => {
  it("health check returns 200", async () => {
    await supertest(createServer())
      .get("/status")
      .expect(200)
      .then((res) => {
        expect(res.ok).toBe(true);
      });
  });

  it("message endpoint says hello", async () => {
    await supertest(createServer())
      .get("/message/jared")
      .expect(200)
      .then((res) => {
        expect(res.body).toEqual({ message: "hello jared" });
      });
  });

  it("logs route patterns instead of personal names from request paths", async () => {
    const writes: string[] = [];
    let resolveLogged: (() => void) | undefined;
    const logged = new Promise<void>((resolve) => {
      resolveLogged = resolve;
    });

    const stdoutSpy = jest
      .spyOn(process.stdout, "write")
      .mockImplementation((chunk: string | Uint8Array) => {
        writes.push(String(chunk));
        if (writes.length === 2) {
          resolveLogged?.();
        }
        return true;
      });

    try {
      await supertest(createServer()).get("/message/jared").expect(200);
      await supertest(createServer())
        .get("/unknown/jared?name=secret")
        .expect(404);
      await logged;
    } finally {
      stdoutSpy.mockRestore();
    }

    const output = writes.join("");
    expect(output).toContain("GET /message/:name 200");
    expect(output).toContain("GET <unmatched> 404");
    expect(output).not.toContain("jared");
    expect(output).not.toContain("secret");
  });
});
