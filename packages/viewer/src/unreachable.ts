/**
 * The `default` of a switch that handles every case: `value` is `never`, so
 * the type checker fails the build when a new case goes unhandled.
 */
export const unreachable = (value: never): never => {
  throw new TypeError(`Unhandled case: ${JSON.stringify(value)}`);
};
