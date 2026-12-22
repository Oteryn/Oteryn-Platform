// Stands in for the TLS edge on the loopback address:
//   node edge.mjs <certificate> <key> <listen port>=<service port>...
// It terminates TLS and relays the bytes to the plain listener of the service.
import cluster from 'node:cluster';
import { readFileSync } from 'node:fs';
import net from 'node:net';
import tls from 'node:tls';

const processes = 2;
// Node's default of 511 would drop part of a burst of 1000 connections.
const backlog = 4096;
const [cert, key, ...routes] = process.argv.slice(2);

if (cluster.isPrimary) {
  let listening = 0;
  cluster.on('listening', () => {
    listening += 1;
    if (listening === processes * routes.length) {
      process.send({ type: 'ready', pids: [process.pid, ...Object.values(cluster.workers).map(worker => worker.process.pid)] });
    }
  });
  cluster.on('exit', () => process.exit(1));
  process.on('disconnect', () => process.exit());
  for (let index = 0; index < processes; index += 1) cluster.fork();
} else {
  for (const [from, to] of routes.map(route => route.split('=').map(Number))) {
    tls.createServer({ cert: readFileSync(cert), key: readFileSync(key), minVersion: 'TLSv1.3', noDelay: true }, client => {
      const service = net.connect({ host: '127.0.0.1', port: to, noDelay: true });
      for (const [socket, other] of [[client, service], [service, client]]) {
        socket.on('error', () => {});
        // Bytes that already arrived still reach the other side.
        socket.on('close', () => other.destroySoon());
      }
      client.pipe(service).pipe(client);
    }).on('tlsClientError', () => {}).listen({ host: '127.0.0.1', port: from, backlog });
  }
}
