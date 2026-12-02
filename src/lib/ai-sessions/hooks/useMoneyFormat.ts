/** 金额格式化：会话页头显示估算费用，固定美元两位小数。 */
export function useMoneyFormat() {
  const format = (value: number, digits = 2) =>
    `$${value.toLocaleString("en-US", {
      minimumFractionDigits: digits,
      maximumFractionDigits: digits,
    })}`;
  return {
    money: format,
    /** 紧凑金额：小于 1 美元显示 3 位小数，其余 2 位。 */
    moneyCompact: (value: number) =>
      Math.abs(value) < 1 ? format(value, 3) : format(value, 2),
  };
}
