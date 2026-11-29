---------------------------- MODULE DeliveryAck ----------------------------
EXTENDS TLC
VARIABLES session, gate, fresh, looked, quiet, inFlight, clearedBy, ackLooked, ackQuiet, surpriseAfter
vars == <<session, gate, fresh, looked, quiet, inFlight, clearedBy, ackLooked, ackQuiet, surpriseAfter>>
Who == {"none", "person", "agent"}
Init == /\ session = "off" /\ gate = "clear" /\ fresh = FALSE /\ looked = FALSE /\ quiet = FALSE /\ inFlight = FALSE
        /\ clearedBy = "none" /\ ackLooked = FALSE /\ ackQuiet = FALSE /\ surpriseAfter = "none"
\* A new session starts with no screenshot of its own, whatever an earlier one saw.
Connect == /\ session = "off" /\ session' = "on" /\ fresh' = FALSE /\ looked' = FALSE
           /\ UNCHANGED <<gate, quiet, inFlight, clearedBy, ackLooked, ackQuiet, surpriseAfter>>
\* Disconnect, shutdown and crash: a send cut off mid-flight stays blocked.
SessionEnds == /\ session = "on" /\ session' = "off" /\ fresh' = FALSE /\ looked' = FALSE
               /\ gate' = (IF gate = "sending" THEN "blocked" ELSE gate)
               /\ inFlight' = (inFlight \/ gate = "sending")
               /\ UNCHANGED <<quiet, clearedBy, ackLooked, ackQuiet, surpriseAfter>>
ObserveClear == /\ session = "on" /\ gate = "clear" /\ fresh' = TRUE
                /\ UNCHANGED <<session, gate, looked, quiet, inFlight, clearedBy, ackLooked, ackQuiet, surpriseAfter>>
ObserveBlocked == /\ session = "on" /\ gate = "blocked" /\ looked' = TRUE
                  /\ UNCHANGED <<session, gate, fresh, quiet, inFlight, clearedBy, ackLooked, ackQuiet, surpriseAfter>>
Send == /\ session = "on" /\ gate = "clear" /\ fresh /\ gate' = "sending" /\ fresh' = FALSE /\ looked' = FALSE /\ quiet' = FALSE
        /\ UNCHANGED <<session, inFlight, clearedBy, ackLooked, ackQuiet, surpriseAfter>>
SendCompletes == /\ gate = "sending" /\ gate' = "clear"
                 /\ UNCHANGED <<session, fresh, looked, quiet, inFlight, clearedBy, ackLooked, ackQuiet, surpriseAfter>>
SendTimesOut == /\ gate = "sending" /\ gate' = "blocked" /\ inFlight' = TRUE
                /\ UNCHANGED <<session, fresh, looked, quiet, clearedBy, ackLooked, ackQuiet, surpriseAfter>>
\* The interrupted button reaches the TV late. A surprise if the gate was already cleared.
LateArrival == /\ inFlight /\ ~quiet /\ inFlight' = FALSE
               /\ surpriseAfter' = (IF gate = "blocked" THEN surpriseAfter ELSE clearedBy)
               /\ UNCHANGED <<session, gate, fresh, looked, quiet, clearedBy, ackLooked, ackQuiet>>
\* ASSUMPTION: once the settle window has passed, the old button can no longer arrive.
SettleWindowPasses == /\ (gate = "blocked" \/ inFlight) /\ gate # "sending" /\ ~quiet /\ quiet' = TRUE /\ inFlight' = FALSE
                      /\ UNCHANGED <<session, gate, fresh, looked, clearedBy, ackLooked, ackQuiet, surpriseAfter>>
\* Proposed MCP tool: needs this session's own look at the blocked screen and the settle window.
AgentAcknowledges == /\ session = "on" /\ gate = "blocked" /\ looked /\ quiet
                     /\ gate' = "clear" /\ clearedBy' = "agent" /\ ackLooked' = looked /\ ackQuiet' = quiet
                     /\ fresh' = FALSE /\ looked' = FALSE
                     /\ UNCHANGED <<session, quiet, inFlight, surpriseAfter>>
\* Existing CLI: a person accepts the risk, with no session connected.
PersonAcknowledges == /\ session = "off" /\ gate = "blocked" /\ gate' = "clear" /\ clearedBy' = "person"
                      /\ UNCHANGED <<session, fresh, looked, quiet, inFlight, ackLooked, ackQuiet, surpriseAfter>>
Next == Connect \/ SessionEnds \/ ObserveClear \/ ObserveBlocked \/ Send \/ SendCompletes \/ SendTimesOut
        \/ LateArrival \/ SettleWindowPasses \/ AgentAcknowledges \/ PersonAcknowledges
Spec == Init /\ [][Next]_vars
TypeOK == /\ session \in {"off", "on"} /\ gate \in {"clear", "sending", "blocked"}
          /\ fresh \in BOOLEAN /\ looked \in BOOLEAN /\ quiet \in BOOLEAN /\ inFlight \in BOOLEAN
          /\ clearedBy \in Who /\ ackLooked \in BOOLEAN /\ ackQuiet \in BOOLEAN /\ surpriseAfter \in Who
\* An old button never lands after the agent cleared the block.
AgentNeverSurprised == surpriseAfter # "agent"
\* The agent cleared the block only having looked and waited.
AgentClearedWithEvidence == clearedBy = "agent" => ackLooked /\ ackQuiet
\* A look at the blocked screen is never carried into another session or another block.
LookIsCurrent == looked => session = "on" /\ gate = "blocked"
\* Permission to send comes from a screenshot taken after the block was cleared.
FreshMeansClear == fresh => session = "on" /\ gate = "clear"
\* Nothing is sent without a connected session.
SendNeedsSession == gate = "sending" => session = "on"
=============================================================================
