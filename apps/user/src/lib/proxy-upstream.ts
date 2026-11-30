/** Copy upstream response headers the browser must see (auth cookies, content-type). */
export function buildProxyResponseHeaders(upstream: Response): Headers {
  const headers = new Headers();
  const contentType = upstream.headers.get("content-type");
  if (contentType) headers.set("content-type", contentType);

  const appendSetCookie = (values: string[]) => {
    for (const value of values) {
      if (value) headers.append("set-cookie", value);
    }
  };

  if (typeof upstream.headers.getSetCookie === "function") {
    appendSetCookie(upstream.headers.getSetCookie());
  } else {
    const single = upstream.headers.get("set-cookie");
    if (single) appendSetCookie([single]);
  }

  return headers;
}