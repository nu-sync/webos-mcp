export const title = 'Unresolved TV action: who may clear the block';
export const state = v => {
  if (v.gate === 'sending') return 'Sending a button';
  if (v.gate === 'clear') {
    if (v.session === 'off') return 'Clear, disconnected';
    return v.fresh ? 'Clear, fresh screenshot: may send' : 'Clear, screenshot needed';
  }
  if (v.session === 'off') return v.quiet ? 'Blocked, disconnected, settled' : 'Blocked, disconnected, may still arrive';
  if (v.looked && v.quiet) return 'Blocked, inspected and settled: agent may clear';
  if (v.looked) return 'Blocked, inspected, still settling';
  return v.quiet ? 'Blocked, settled, not yet inspected' : 'Blocked, not inspected, still settling';
};
const steps = {Connect:'Connect', SessionEnds:'Disconnect or crash', ObserveClear:'Take screenshot', ObserveBlocked:'Inspect the blocked screen', Send:'Send button', SendCompletes:'Send completes', SendTimesOut:'Send times out', LateArrival:'Old button arrives late', SettleWindowPasses:'Settle window passes', AgentAcknowledges:'Agent clears block (tv_acknowledge_delivery)', PersonAcknowledges:'Person clears block (CLI)'};
export const step = a => steps[a] ?? a;
