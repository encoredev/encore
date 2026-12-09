// The payments service: a gRPC server with one method of each kind.
import * as grpc from "@grpc/grpc-js";
import * as protoLoader from "@grpc/proto-loader";
import { fileURLToPath } from "node:url";
import { listenAddr, log } from "../lib/service";

const definition = protoLoader.loadSync(
  fileURLToPath(new URL("./proto/payments/v1/payments.proto", import.meta.url)),
  { keepCase: false, longs: String, enums: String, defaults: true },
);
const pkg = grpc.loadPackageDefinition(definition) as any;

let nextCharge = 1;
const STATUSES = ["created", "authorized", "captured", "settled", "paid_out"];

const server = new grpc.Server();
server.addService(pkg.payments.v1.PaymentService.service, {
  Charge(call: grpc.ServerUnaryCall<any, any>, callback: grpc.sendUnaryData<any>) {
    const { amount, currency, customerId } = call.request;
    if (!customerId) {
      log("warn", "charge rejected", { reason: "missing customer_id" });
      return callback({ code: grpc.status.INVALID_ARGUMENT, details: "customer_id is required" });
    }
    const id = `ch_${nextCharge++}`;
    log("info", "charged card", { id, amount });
    callback(null, { id, amount, currency, status: "captured" });
  },

  WatchCharges(call: grpc.ServerWritableStream<any, any>) {
    const chargeId = call.request.chargeId || "ch_1";
    log("info", "watching charge", { chargeId });
    let sequence = 0;
    const timer = setInterval(() => {
      call.write({ chargeId, sequence: sequence + 1, status: STATUSES[sequence] });
      sequence += 1;
      if (sequence === STATUSES.length) {
        clearInterval(timer);
        call.end();
      }
    }, 1000);
    call.on("cancelled", () => clearInterval(timer));
  },

  UploadReceipts(call: grpc.ServerReadableStream<any, any>, callback: grpc.sendUnaryData<any>) {
    let count = 0;
    call.on("data", () => (count += 1));
    call.on("end", () => {
      log("info", "received receipts", { count });
      callback(null, { count });
    });
  },

  ChargeChat(call: grpc.ServerDuplexStream<any, any>) {
    call.on("data", (msg: { text: string }) => call.write({ text: `received: ${msg.text}` }));
    call.on("end", () => call.end());
  },
});

const { hostname, port } = listenAddr();
server.bindAsync(`${hostname}:${port}`, grpc.ServerCredentials.createInsecure(), (err) => {
  if (err) throw err;
  log("info", "payments listening", { addr: `${hostname}:${port}` });
});
