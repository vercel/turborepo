import { Title } from "@solidjs/meta";
import { createRouter } from "@solidjs/router";
import { Loading, lazy } from "solid-js";
import "./app.css";

const Router = createRouter({
  routes: [
    { path: "/", component: lazy(() => import("./routes/index")) },
    { path: "/about", component: lazy(() => import("./routes/about")) },
    { path: "*404", component: lazy(() => import("./routes/[...404]")) },
  ],
});

export default function App() {
  return (
    <Router>
      {(props) => (
        <>
          <Title>Solid - Basic</Title>
          <a href="/">Index</a>
          <a href="/about">About</a>
          <Loading>{props.children}</Loading>
        </>
      )}
    </Router>
  );
}
