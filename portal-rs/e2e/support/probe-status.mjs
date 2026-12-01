// The readiness deadline covers connection, TLS, headers and the response body.
export function probeStatus(request, options, signal, body) {
  return new Promise((resolve, reject) => {
    const req = request({ ...options, signal }, res => {
      res.on('error', reject);
      res.on('end', () => resolve(res.statusCode));
      res.resume();
    });
    req.on('error', reject);
    req.end(body);
  });
}
