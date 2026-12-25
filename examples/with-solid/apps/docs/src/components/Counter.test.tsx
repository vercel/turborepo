import { afterEach, describe, it, expect } from "vitest";
import { render } from "@solidjs/web";
import { getByRole, waitFor } from "@testing-library/dom";
import userEvent from "@testing-library/user-event";
import Counter from "./Counter";

let dispose: (() => void) | undefined;

afterEach(() => {
  dispose?.();
  document.body.replaceChildren();
});

describe("<Counter />", () => {
  it("increments value", async () => {
    const container = document.createElement("div");
    document.body.append(container);
    dispose = render(() => <Counter />, container);
    const button = getByRole(container, "button");
    expect(button).toBeInTheDocument();
    expect(button).toHaveTextContent("Docs Clicks: 0");
    const user = userEvent.setup();
    await user.click(button);
    await waitFor(() => expect(button).toHaveTextContent("Docs Clicks: 1"));
    await user.click(button);
    await waitFor(() => expect(button).toHaveTextContent("Docs Clicks: 2"));
  });
});
