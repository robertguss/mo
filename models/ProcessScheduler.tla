------------------------ MODULE ProcessScheduler ------------------------
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Bug, Cap, MaxSeq, MaxRestarts

VARIABLES alive, w1Q, supQ, sent, recv, waitSend,
          askOpen, askGen, askMon, askQ, askReplySent, askSeenDown, askMonExpected,
          linkedW1, restarts, fifoOk

vars == <<alive, w1Q, supQ, sent, recv, waitSend,
          askOpen, askGen, askMon, askQ, askReplySent, askSeenDown, askMonExpected,
          linkedW1, restarts, fifoOk>>

Senders == {"c", "w2"}
Procs == {"s", "c", "w1", "w2"}

Origin(e) == e[2]

DataCount(q) == Cardinality({i \in 1..Len(q) : q[i][1] = "data"})

Eligible(q) ==
  {i \in 1..Len(q) : \A j \in 1..(i - 1) : Origin(q[j]) # Origin(q[i])}

RemoveAt(q, idx) == SubSeq(q, 1, idx - 1) \o SubSeq(q, idx + 1, Len(q))

Init ==
  /\ alive = [p \in Procs |-> TRUE]
  /\ w1Q = <<>>
  /\ supQ = <<>>
  /\ sent = [p \in Senders |-> 0]
  /\ recv = [p \in Senders |-> 0]
  /\ waitSend = [p \in Senders |-> "none"]
  /\ askOpen = FALSE
  /\ askGen = 0
  /\ askMon = FALSE
  /\ askQ = <<>>
  /\ askReplySent = FALSE
  /\ askSeenDown = FALSE
  /\ askMonExpected = FALSE
  /\ linkedW1 = TRUE
  /\ restarts = 0
  /\ fifoOk = TRUE

SendW1(p) ==
  /\ alive[p]
  /\ alive["w1"]
  /\ waitSend[p] = "none"
  /\ sent[p] < MaxSeq
  /\ (DataCount(w1Q) < Cap \/ Bug = "bound")
  /\ sent' = [sent EXCEPT ![p] = @ + 1]
  /\ w1Q' = Append(w1Q, <<"data", p, sent[p] + 1>>)
  /\ UNCHANGED <<alive, supQ, recv, waitSend,
                 askOpen, askGen, askMon, askQ, askReplySent, askSeenDown, askMonExpected,
                 linkedW1, restarts, fifoOk>>

SendWaitBlock(p) ==
  /\ alive[p]
  /\ alive["w1"]
  /\ waitSend[p] = "none"
  /\ sent[p] < MaxSeq
  /\ DataCount(w1Q) = Cap
  /\ waitSend' = [waitSend EXCEPT ![p] = "w1"]
  /\ UNCHANGED <<alive, w1Q, supQ, sent, recv,
                 askOpen, askGen, askMon, askQ, askReplySent, askSeenDown, askMonExpected,
                 linkedW1, restarts, fifoOk>>

SendWaitTimeout(p) ==
  /\ waitSend[p] = "w1"
  /\ waitSend' = [waitSend EXCEPT ![p] = "none"]
  /\ UNCHANGED <<alive, w1Q, supQ, sent, recv,
                 askOpen, askGen, askMon, askQ, askReplySent, askSeenDown, askMonExpected,
                 linkedW1, restarts, fifoOk>>

RecvW1 ==
  /\ alive["w1"]
  /\ Len(w1Q) > 0
  /\ \E idx \in (IF Bug = "fifo" THEN 1..Len(w1Q) ELSE Eligible(w1Q)) :
       LET entry == w1Q[idx]
           p == entry[2]
           seq == entry[3]
           popped == RemoveAt(w1Q, idx)
           waiters == {w \in Senders : waitSend[w] = "w1"}
       IN /\ fifoOk' = (fifoOk /\ seq > recv[p])
          /\ recv' = [recv EXCEPT ![p] = seq]
          /\ IF waiters # {} /\ DataCount(popped) < Cap
             THEN \E w \in waiters :
                    /\ sent' = [sent EXCEPT ![w] = @ + 1]
                    /\ w1Q' = Append(popped, <<"data", w, sent[w] + 1>>)
                    /\ waitSend' = [waitSend EXCEPT ![w] = "none"]
             ELSE /\ w1Q' = popped
                  /\ UNCHANGED <<sent, waitSend>>
  /\ UNCHANGED <<alive, supQ,
                 askOpen, askGen, askMon, askQ, askReplySent, askSeenDown, askMonExpected,
                 linkedW1, restarts>>

OpenAsk ==
  /\ alive["c"]
  /\ ~askOpen
  /\ askOpen' = TRUE
  /\ askGen' = restarts
  /\ askMon' = FALSE
  /\ askQ' = <<>>
  /\ askReplySent' = FALSE
  /\ askSeenDown' = FALSE
  /\ askMonExpected' = FALSE
  /\ UNCHANGED <<alive, w1Q, supQ, sent, recv, waitSend, linkedW1, restarts, fifoOk>>

MonitorAsk ==
  /\ alive["c"]
  /\ askOpen
  /\ ~askMon
  /\ ~askMonExpected
  /\ IF alive["w1"] /\ askGen = restarts
     THEN /\ askMon' = TRUE
          /\ UNCHANGED <<askQ, askMonExpected>>
     ELSE /\ askMon' = FALSE
          /\ askQ' = Append(askQ, <<"down", "w1">>)
          /\ askMonExpected' = TRUE
  /\ UNCHANGED <<alive, w1Q, supQ, sent, recv, waitSend,
                 askOpen, askGen, askReplySent, askSeenDown, linkedW1, restarts, fifoOk>>

WorkerReplyAsk ==
  /\ alive["w1"]
  /\ askOpen
  /\ askGen = restarts
  /\ ~askReplySent
  /\ DataCount(askQ) < 1
  /\ askReplySent' = TRUE
  /\ askQ' = Append(askQ, <<"data", "w1">>)
  /\ UNCHANGED <<alive, w1Q, supQ, sent, recv, waitSend,
                 askOpen, askGen, askMon, askSeenDown, askMonExpected, linkedW1, restarts, fifoOk>>

RecvAsk ==
  /\ alive["c"]
  /\ askOpen
  /\ Len(askQ) > 0
  /\ \E idx \in (IF Bug = "fifo" THEN 1..Len(askQ) ELSE Eligible(askQ)) :
       LET entry == askQ[idx]
       IN /\ askQ' = RemoveAt(askQ, idx)
          /\ IF entry[1] = "data"
             THEN /\ fifoOk' = (fifoOk /\ ~askSeenDown)
                  /\ UNCHANGED askSeenDown
             ELSE /\ askSeenDown' = TRUE
                  /\ UNCHANGED fifoOk
  /\ UNCHANGED <<alive, w1Q, supQ, sent, recv, waitSend,
                 askOpen, askGen, askMon, askReplySent, askMonExpected, linkedW1, restarts>>

CloseAsk ==
  /\ alive["c"]
  /\ askOpen
  /\ askOpen' = FALSE
  /\ askGen' = 0
  /\ askMon' = IF Bug = "close" THEN askMon ELSE FALSE
  /\ askQ' = <<>>
  /\ askReplySent' = FALSE
  /\ askSeenDown' = FALSE
  /\ askMonExpected' = FALSE
  /\ UNCHANGED <<alive, w1Q, supQ, sent, recv, waitSend, linkedW1, restarts, fifoOk>>

ExitW1 ==
  /\ alive["w1"]
  /\ alive' = [alive EXCEPT !["w1"] = FALSE]
  /\ w1Q' = <<>>
  /\ waitSend' = IF Bug = "wakeup"
                 THEN waitSend
                 ELSE [p \in Senders |-> "none"]
  /\ askMon' = FALSE
  /\ IF askMon /\ askOpen
     THEN /\ askMonExpected' = TRUE
          /\ askQ' = IF Bug = "monitor"
                     THEN askQ
                     ELSE Append(askQ, <<"down", "w1">>)
     ELSE UNCHANGED <<askMonExpected, askQ>>
  /\ linkedW1' = FALSE
  /\ supQ' = IF linkedW1 /\ alive["s"]
             THEN Append(supQ, <<"exit", "w1">>)
             ELSE supQ
  /\ UNCHANGED <<sent, recv, askOpen, askGen, askReplySent, askSeenDown, restarts, fifoOk>>

SupHandleExit ==
  /\ alive["s"]
  /\ Len(supQ) > 0
  /\ ~alive["w1"]
  /\ supQ' = Tail(supQ)
  /\ IF restarts < MaxRestarts \/ Bug = "restart"
     THEN /\ restarts' = restarts + 1
          /\ alive' = [alive EXCEPT !["w1"] = TRUE]
          /\ linkedW1' = TRUE
          /\ recv' = [p \in Senders |-> sent[p]]
     ELSE /\ alive' = [alive EXCEPT !["s"] = FALSE]
          /\ linkedW1' = FALSE
          /\ UNCHANGED <<restarts, recv>>
  /\ UNCHANGED <<w1Q, sent, waitSend,
                 askOpen, askGen, askMon, askQ, askReplySent, askSeenDown, askMonExpected, fifoOk>>

Next ==
  \/ (\E p \in Senders : SendW1(p) \/ SendWaitBlock(p) \/ SendWaitTimeout(p))
  \/ RecvW1
  \/ OpenAsk
  \/ MonitorAsk
  \/ WorkerReplyAsk
  \/ RecvAsk
  \/ CloseAsk
  \/ ExitW1
  \/ SupHandleExit

Spec == Init /\ [][Next]_vars

MailboxBounds ==
  /\ DataCount(w1Q) <= Cap
  /\ DataCount(askQ) <= 1
  /\ (~askOpen => Len(askQ) = 0)

PerSenderFifo == fifoOk

MonitorLinkDelivery ==
  /\ (~alive["w1"] => ~askMon /\ ~linkedW1)
  /\ (askMonExpected =>
        (askSeenDown \/ \E i \in 1..Len(askQ) : askQ[i][1] = "down"))

CallerMailboxCleanup == ~askOpen => (~askMon /\ Len(askQ) = 0)

NoLostWakeups ==
  \A p \in Senders :
    waitSend[p] = "w1" => (alive["w1"] /\ DataCount(w1Q) = Cap)

RestartIntensityBounded ==
  /\ (alive["s"] => restarts <= MaxRestarts)
  /\ (~alive["s"] => (~alive["w1"] /\ ~linkedW1))

=========================================================================
