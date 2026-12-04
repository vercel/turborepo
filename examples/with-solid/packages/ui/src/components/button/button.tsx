import { omit } from "solid-js";
import { dynamic, type JSX, type ValidComponent } from "@solidjs/web";
import { cn } from "../../utils/index";

type ButtonProps = JSX.ButtonHTMLAttributes<HTMLButtonElement> & {
  asChild?: ValidComponent;
};

export function Button(props: ButtonProps) {
  const Element = dynamic(() => props.asChild ?? "button");
  const rest = omit(props, "asChild", "class");

  return (
    <Element
      {...rest}
      class={cn(
        "flex items-center justify-center gap-3 outline-none cursor-pointer p-4 rounded-sm text-[1rem] w-full mx-auto",
        props.class,
      )}
    />
  );
}
