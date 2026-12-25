import { Title } from "@solidjs/meta";
import { createRouter } from "@solidjs/router";
import { Loading, lazy } from "solid-js";
import "./app.css";

const Router = createRouter({
  routes: [{ path: "/", component: lazy(() => import("./routes/index")) }],
});

export default function App() {
  return (
    <Router>
      {(props) => (
        <>
          <Title>Solid - with Vitest</Title>
          <Loading>{props.children}</Loading>
        </>
      )}
    </Router>
  );
}
