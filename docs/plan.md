# craft-repository — piano

Stato: v1 del 18/12/2026, scritta da Claude. Decisioni di Mauro del 18/12/2026, valide per tutte le sue app.

## Scopo

Un server che conserva i dati delle app Craft senza poterli leggere. Le app (CashCraft, BalanceCraft, DiaryCraft,
MusicCraft e altre) lavorano su dati locali, in una cartella sincronizzata oppure su un server di questo tipo. Chiunque
può ospitarne uno; un servizio ospitato può offrirlo già pronto. Tutti parlano lo stesso protocollo aperto e passano
gli stessi test di conformità, quindi sono intercambiabili.

## Decisioni

- **Codice aperto**, MIT OR Apache-2.0, come le app. Il codice comune (protocollo, libreria client, server) sta qui e
  non in un'app.
- **Database relazionale con un record per elemento**, non un file sostituito intero: si scrive solo ciò che cambia,
  in transazione; le modifiche si scaricano per numero di sequenza; due dispositivi si fondono record per record. Il
  server supporta PostgreSQL e SQLite, con gli stessi test.
- **Il server non legge i dati.** Record, chiavi e allegati sono cifrati sul dispositivo; le colonne del database
  contengono byte opachi. Somme, filtri e report restano sul dispositivo.
- **Chiavi:** una chiave casuale per spazio, conservata in «slot» cifrati con la passphrase dell'utente (Argon2id) e
  con una chiave di recupero obbligatoria; più avanti una passkey con l'estensione PRF. Un account e una passphrase
  aprono tutti gli spazi dell'utente.
- **Granularità:** un record per elemento, con dimensioni arrotondate a taglie fisse. Il server vede quanti elementi
  ci sono e quando cambiano, non che cosa contengono.
- **Conflitti:** il server rifiuta una scrittura basata su una versione vecchia; la regola di fusione è dell'app.
- **Client:** prima le app per computer e telefono; il client web dopo, con build riproducibili e hash pubblicati.

## Passi

1. Protocollo scritto ([protocol.md](protocol.md)), tipi, server di riferimento in memoria e test di conformità
   (fatto, PR #1).
2. Libreria client ([encryption.md](encryption.md)): chiavi, slot, cifratura dei record con XChaCha20-Poly1305 e
   dati associati (spazio e id: la versione la assegna il server dopo la cifratura, quindi non può farne parte),
   dimensioni arrotondate, sessione sul server (PR #2); coda di uscita, giro di sincronizzazione e record di stato
   sigillato dai dispositivi, che scopre un server che restituisce versioni vecchie o tace record ([sync.md](sync.md),
   PR #3).
3. Server HTTP in Rust su PostgreSQL e su SQLite, che passa la suite attraverso la rete ([server.md](server.md)). Le
   regole del protocollo stanno in un solo crate, `service`, usato anche dal server di riferimento.
4. CashCraft sul server: coda di uscita nel database, un movimento con le sue righe come un record, conflitti da
   rivedere; poi le app per telefono.
5. BalanceCraft, DiaryCraft, MusicCraft, una alla volta.

## Fuori

Account, accesso e pagamenti di un servizio ospitato non sono nel protocollo: ogni server li fa a modo suo. I file
audio delle app musicali restano nelle loro cartelle.
