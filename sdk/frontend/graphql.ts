/** GraphQL response errors, shared by the query and subscription paths. */

/** A single error entry from a GraphQL response. */
export interface GraphQLError {
  message: string;
  path?: (string | number)[];
  extensions?: unknown;
  [key: string]: unknown;
}

/**
 * Error thrown when a GraphQL response contains one or more errors. Partial
 * data is discarded.
 */
export class GraphQLRequestError extends Error {
  constructor(public readonly errors: GraphQLError[]) {
    super("graphql: " + errors.map((e) => e.message).join("; "));
    this.name = "GraphQLRequestError";
  }
}
