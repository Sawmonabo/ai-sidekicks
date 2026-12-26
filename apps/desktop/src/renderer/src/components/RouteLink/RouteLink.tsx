import { formatRoute, type AppRoute } from "#renderer/routing/routes.js";

/** The window decides whether to leave the current screen or focus another window. */
export interface RouteNavigation {
  navigate(route: AppRoute): void;
}

/** Follow a console address in the window displaying the link. */
export function RouteLink({
  navigation,
  route,
  ...props
}: Pick<
  React.ComponentPropsWithoutRef<"a">,
  "aria-current" | "children" | "className" | "tabIndex"
> & {
  readonly navigation: RouteNavigation;
  readonly route: AppRoute;
}): React.JSX.Element {
  return (
    <a
      {...props}
      href={formatRoute(route)}
      onClick={(event) => {
        // The window publishes its address only after accepting the move.
        event.preventDefault();
        event.stopPropagation();
        navigation.navigate(route);
      }}
    />
  );
}
