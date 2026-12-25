//! 站点配方：每个文件封装一个站点的搜索/提取逻辑，
//! 只依赖通用协议指令（navigate / scrape / click 等），扩展与协议保持通用。
//! 配方结束或重试时保留标签页，由 server 按容量淘汰，也可显式关闭。

pub mod googlesearch;
pub mod googletrends;
pub mod oldgoogletrends;
pub mod querydomains;
pub mod redditsearch;
pub(crate) mod x_collect;
pub mod xsearch;
pub mod xtweetinfo;
pub mod xuserinfo;
pub mod youtubeinfo;
pub mod youtuberinfo;
pub mod youtubesearch;
