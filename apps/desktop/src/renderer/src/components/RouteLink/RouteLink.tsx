import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { formatRoute, type AppRoute } from "#renderer/routing/routes.js";

/** Follow a console address in the window displaying the link. */
export function RouteLink({
  route,
  ...props
}: Pick<
  React.ComponentPropsWithoutRef<"a">,
  "aria-current" | "children" | "className" | "title"
> & {
  readonly route: AppRoute;
}): React.JSX.Element {
  const ownerWindow = useOwnerWindow();
  const hash = formatRoute(route);
  return (
    <a
      {...props}
      href={hash}
      onClick={(event) => {
        // A blank window resolves a bare fragment against its opener and reloads the console.
        event.preventDefault();
        event.stopPropagation();
        ownerWindow.location.hash = hash;
      }}
    />
  );
}
