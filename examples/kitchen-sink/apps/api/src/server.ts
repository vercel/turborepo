import bodyParser from "body-parser";
import express, { type Express, type Request, type Response } from "express";
import morgan from "morgan";
import cors from "cors";

const { json, urlencoded } = bodyParser;

const redactedRoute = (req: Request) => {
  const routePath: unknown = req.route?.path;
  return typeof routePath === "string"
    ? `${req.baseUrl}${routePath}`
    : "<unmatched>";
};

const logFormat: morgan.FormatFn<Request, Response> = (tokens, req, res) =>
  [
    tokens.method(req, res),
    redactedRoute(req),
    tokens.status(req, res),
    `${tokens["response-time"](req, res)} ms`,
  ].join(" ");

export const createServer = (): Express => {
  const app = express();
  app
    .disable("x-powered-by")
    .use(morgan<Request, Response>(logFormat))
    .use(urlencoded({ extended: true }))
    .use(json())
    .use(cors())
    .get("/message/:name", (req, res) => {
      return res.json({ message: `hello ${req.params.name}` });
    })
    .get("/status", (_, res) => {
      return res.json({ ok: true });
    });

  return app;
};
