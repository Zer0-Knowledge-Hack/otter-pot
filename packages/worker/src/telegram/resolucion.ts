/**
 * Resolución on-chain de un reto con consenso — la ÚNICA ruta de envío (#26).
 *
 * Todo lo que mueve fondos del pozo pasa por `resolverEnCadena`, y solo después de
 * ganar el derecho de envío (`beginSubmit`, un CAS atómico con lease). Así, `/confirmar`
 * y `/reintentar` comparten una sola ruta y como máximo hay una tx en vuelo por reto.
 *
 * Orden: beginSubmit -> leer `challengeStatus` -> guarda de consenso + envío ->
 * markSubmitted -> esperar recibo -> releer estado -> markConfirmed | markFailed -> historial.
 *
 * Una tx difundida cuyo resultado no se pudo comprobar NO se marca como fallida: queda
 * `submitted` con su hash y el candado tomado hasta que vence el lease. Recién entonces
 * `/reintentar` relee el estado on-chain y, si sigue sin resolverse, reenvía.
 * El historial se escribe solo cuando `markConfirmed` informa la PRIMERA confirmación.
 */

import type { ConsensusGateway } from "../consensus/gateway";
import { buildAndSendConfirmResult } from "../confirmTx";
import type { ChainClient } from "./chain";
import { describirErrorDeContrato, RetoNoResueltoError, TransaccionRevertidaError } from "./errores";
import { keys, readJson, writeJson } from "./store";
import type { KeyValueStore } from "./store";
import type { Historial, RetoRegistrado } from "./retos";

/** Valores de `challengeStatus` del contrato (ver `ESTADOS` en `./chain`). */
const ESTADO_RESUELTO = 2;
const ESTADO_REEMBOLSADO = 3;

const HISTORIAL_VACIO: Historial = { jugados: 0, ganados: 0, totalMovido: 0 };

export interface ResolucionDeps {
  consensus: ConsensusGateway;
  store: KeyValueStore;
  chain: ChainClient;
  /** Reloj inyectable; por defecto `Date.now`. */
  now?: () => number;
}

export type ResolucionResultado =
  /** El reto quedó `confirmed`. `txHash` es null si ya estaba resuelto on-chain. */
  | { kind: "confirmed"; txHash: string | null; alreadySettled: boolean; winner: string }
  /** Otro holder ya lo había confirmado. No se hizo nada. */
  | { kind: "already_confirmed" }
  /** Hay un envío en vuelo con lease vigente. No se hizo nada. */
  | { kind: "in_progress"; phase: string }
  /** La tx se difundió pero no se pudo comprobar su resultado. El candado sigue tomado. */
  | { kind: "unconfirmed"; txHash: string }
  /** Todavía no hay consenso. No se hizo nada. */
  | { kind: "not_ready" }
  /** El reto quedó `failed`. `motivo` es legible para el usuario. */
  | { kind: "failed"; reason: string; motivo: string };

/** Mensaje legible de cualquier error capturado. */
const mensajeDe = (error: unknown): string => (error instanceof Error ? error.message : String(error));

/** Suma el reto al historial de cada participante, marcando al ganador. */
export async function registrarEnHistorial(
  store: KeyValueStore,
  reto: RetoRegistrado,
  ganadorWallet: string,
): Promise<void> {
  const pozo = reto.deposito * reto.participantes.length;
  const ganador = ganadorWallet.toLowerCase();
  for (const p of reto.participantes) {
    const previo = (await readJson<Historial>(store, keys.userHistory(p.userId))) ?? HISTORIAL_VACIO;
    await writeJson(store, keys.userHistory(p.userId), {
      jugados: previo.jugados + 1,
      ganados: previo.ganados + (p.wallet.toLowerCase() === ganador ? 1 : 0),
      totalMovido: previo.totalMovido + pozo,
    });
  }
}

export async function resolverEnCadena(deps: ResolucionDeps, reto: RetoRegistrado): Promise<ResolucionResultado> {
  const { consensus, chain, store } = deps;
  const id = reto.challengeId;
  const now = deps.now ?? Date.now;

  const begin = await consensus.beginSubmit(id, now());
  if (!begin.granted) {
    if (begin.phase === "confirmed") return { kind: "already_confirmed" };
    if (begin.phase === "collecting") return { kind: "not_ready" };
    return { kind: "in_progress", phase: begin.phase };
  }
  const { attempt, winner } = begin;

  const fallar = async (reason: string, motivo: string): Promise<ResolucionResultado> => {
    await consensus.markFailed(id, attempt, reason);
    return { kind: "failed", reason, motivo };
  };

  const confirmar = async (txHash: string | null, alreadySettled: boolean): Promise<ResolucionResultado> => {
    const marca = await consensus.markConfirmed(id, attempt, txHash);
    if (!marca.ok) return { kind: "in_progress", phase: marca.phase };
    // El historial se escribe una sola vez, en la primera confirmación del reto.
    if (marca.firstConfirmation) await registrarEnHistorial(store, reto, winner);
    return { kind: "confirmed", txHash, alreadySettled, winner };
  };

  // Siempre se lee el estado on-chain ANTES de enviar: hace seguro reenviar tras un lease vencido.
  let estado: number;
  try {
    estado = await chain.estadoDeReto(BigInt(id));
  } catch (error) {
    const motivo = mensajeDe(error);
    return fallar(`status_read_failed: ${motivo}`, motivo);
  }
  if (estado === ESTADO_RESUELTO) return confirmar(null, true);
  if (estado === ESTADO_REEMBOLSADO) {
    return fallar("refunded_onchain", "El reto ya fue reembolsado en la cadena, así que no se puede resolver.");
  }

  let difundida: string | undefined;
  let txHash: string;
  try {
    // Se reusa la guarda de `confirmTx.ts`: relee el consenso y aborta si el ganador no coincide.
    // `confirmarResultado` espera el recibo y relee el estado dentro de la cola del operador.
    txHash = await buildAndSendConfirmResult(
      { reader: consensus, challengeId: id, expectedWinner: winner, contractAddress: chain.poolAddress },
      {
        writeContract: (call) =>
          chain.confirmarResultado(call.args[0], call.args[1], {
            alEnviar: async (hash) => {
              difundida = hash;
              await consensus.markSubmitted(id, attempt, hash);
            },
          }),
      },
    );
  } catch (error) {
    const motivo = describirErrorDeContrato(error);
    if (error instanceof TransaccionRevertidaError) return fallar("receipt_reverted", motivo);
    if (error instanceof RetoNoResueltoError) return fallar(`not_resolved: ${motivo}`, motivo);
    if (difundida === undefined) return fallar(`send_failed: ${motivo}`, motivo);
    // Se reintenta guardar el hash por si falló en `alEnviar`; si ya estaba, no cambia nada.
    try {
      await consensus.markSubmitted(id, attempt, difundida);
    } catch (fallo) {
      console.error(`resolucion: no pude guardar el hash ${difundida} del reto ${id}`, fallo);
    }
    return { kind: "unconfirmed", txHash: difundida };
  }

  return confirmar(txHash, false);
}
