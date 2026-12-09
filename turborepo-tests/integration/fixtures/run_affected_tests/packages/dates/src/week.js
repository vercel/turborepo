function week(date) {
  return Math.floor(date.getUTCDate() / 7);
}

module.exports = { week };
